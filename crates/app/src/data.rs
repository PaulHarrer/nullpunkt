//! Data and Structure tab state (ports of `DataTab.tsx`, `GridInspector.tsx`,
//! `StructureTab.tsx`), page formatting off the UI thread, and the async
//! `Latest` slots that feed them.
//!
//! Page rows are converted to a compact columnar cache on Tokio (`PreparedPage`),
//! then wrapped in `Rc<str>` display strings once when the answer lands. The
//! view builds cells from that cache without formatting values per frame.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use app_core::dto::ExportResult;
use app_core::error::CommandError;
use app_core::service;
use db_core::{
    ColumnInfo, ExportFormat, ForeignKeyInfo, IndexInfo, ResultColumn, RowsPage, RowsRequest,
    SortDirection, SortSpec, SqlDialect, TableInfo, TableKind, TableRef, TableSchema,
};
use rune::{KeyEvent, Latest, TextEdit, Tx, WakeKey, Waker};
use rune_kit::{
    DateFieldState, DateOrder, DateTimeFieldState, DateTimeValue, DateValue, MenuState,
    SelectState, TableState, TimeValue,
};
use uuid::Uuid;

use crate::bridge;
use crate::data::export_queue::ExportNotice;
use crate::grid::{self, GridColumn, GridCoordinate, GridNavKey, cell_key};
use crate::grid_prefs::TableGridPrefs;
use crate::i18n::localize_error;
use crate::limits::{DEFAULT_LIMITS, page_size_options};
use crate::manager::DisplayError;
use crate::result_grid::GridOwner;
use crate::saved_queries::NameTarget;
use crate::state::AppState;
use crate::tabs::{TabKind, TabStats};

pub const GUTTER_COLUMN_ID: &str = "#row";
pub const INSPECTOR_MIN_WIDTH: f32 = 240.0;
pub const INSPECTOR_MAX_WIDTH: f32 = 640.0;
pub const INSPECTOR_DEFAULT_WIDTH: f32 = 360.0;
pub const ACTIVE_CELL_KEY: &str = "active-cell";
/// Stop auto-paginating once this many rows are loaded; Next still works.
pub const AUTO_PAGINATE_MAX_ROWS: usize = 50_000;

static NEXT_WAKE_KEY: AtomicU64 = AtomicU64::new(1);

mod export_queue {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ExportTone {
        Ok,
        Info,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ExportNotice {
        pub tone: ExportTone,
        pub text: String,
    }
}

pub use export_queue::{ExportNotice as DataExportNotice, ExportTone};

// ---------------------------------------------------------------------------
// Compact page cache
// ---------------------------------------------------------------------------

/// One cell on the UI thread: the full raw text and an optional display text
/// when it differs (newlines/tabs made visible or the 200-char display cap).
#[derive(Clone, Debug)]
pub struct UiCell {
    pub raw: Option<Rc<str>>,
    pub display: Option<Rc<str>>,
}

impl UiCell {
    pub fn is_null(&self) -> bool {
        self.raw.is_none()
    }

    pub fn raw(&self) -> Option<&str> {
        self.raw.as_deref()
    }

    pub fn display(&self) -> Option<&Rc<str>> {
        if self.raw.is_none() {
            None
        } else {
            Some(
                self.display
                    .as_ref()
                    .or(self.raw.as_ref())
                    .expect("raw present"),
            )
        }
    }
}

/// Off-thread prepared cell (Send) before conversion to `Rc<str>`.
#[derive(Clone, Debug)]
pub enum PreparedCell {
    Null,
    Same(String),
    Formatted { raw: String, display: String },
}

/// Columnar display cache built on Tokio from a `RowsPage`.
pub struct PreparedPage {
    pub offset: u64,
    pub limit: u32,
    pub elapsed_ms: f64,
    pub row_count: u64,
    pub has_more: bool,
    pub columns: Vec<ResultColumn>,
    pub numeric: Vec<bool>,
    pub boolean: Vec<bool>,
    pub truncated: Vec<[u32; 2]>,
    pub cells: Vec<Vec<PreparedCell>>,
}

fn prepare_cell(value: Option<String>) -> PreparedCell {
    let Some(raw) = value else {
        return PreparedCell::Null;
    };
    let needs_visible_controls = raw.bytes().any(|b| b == b'\n' || b == b'\r' || b == b'\t');
    let too_long = raw.encode_utf16().count() > grid::GRID_CELL_DISPLAY_CHARS;
    if !needs_visible_controls && !too_long {
        return PreparedCell::Same(raw);
    }
    let display = grid::display_cell(&raw, grid::GRID_CELL_DISPLAY_CHARS);
    PreparedCell::Formatted {
        raw,
        display: display.text,
    }
}

impl PreparedPage {
    /// Format one page into a columnar display cache; runs off the UI thread.
    pub fn from_rows_page(page: RowsPage) -> Self {
        let RowsPage {
            result,
            offset,
            limit,
            elapsed_ms,
        } = page;
        let columns = result.columns;
        let grid_columns: Vec<GridColumn> = columns
            .iter()
            .map(|c| GridColumn::new(c.name.clone(), c.type_name.clone()))
            .collect();
        let numeric = grid::detect_numeric_columns(&grid_columns, &result.rows, 50);
        let boolean = grid::detect_boolean_columns(&grid_columns, &result.rows, 50);
        let col_count = columns.len();
        let row_count = result.rows.len();
        let mut cells: Vec<Vec<PreparedCell>> = (0..col_count)
            .map(|_| Vec::with_capacity(row_count))
            .collect();
        for row in result.rows {
            let mut iter = row.into_iter();
            for column in &mut cells {
                column.push(prepare_cell(iter.next().flatten()));
            }
        }
        // Pad any short rows defensively.
        for column in &mut cells {
            while column.len() < row_count {
                column.push(PreparedCell::Null);
            }
        }
        Self {
            offset,
            limit,
            elapsed_ms,
            row_count: result.row_count,
            has_more: result.has_more,
            columns,
            numeric,
            boolean,
            truncated: result.truncated_cells,
            cells,
        }
    }
}

const ROW_ID_LEN: usize = 8;

fn write_hex8(out: &mut String, value: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [b'0'; ROW_ID_LEN];
    let mut n = value;
    for index in (0..ROW_ID_LEN).rev() {
        buf[index] = HEX[n & 0xf];
        n >>= 4;
    }
    out.push_str(std::str::from_utf8(&buf[..]).expect("ascii hex"));
}

/// UI-side page cache: columnar cells with `Rc<str>` display strings.
pub struct GridPage {
    pub offset: u64,
    pub limit: u32,
    pub elapsed_ms: f64,
    pub row_count: u64,
    pub has_more: bool,
    pub columns: Vec<GridColumn>,
    pub numeric: Rc<[bool]>,
    pub boolean: Rc<[bool]>,
    pub truncated: HashSet<u64>,
    pub cells: Vec<Vec<UiCell>>,
    pub row_ids: Box<str>,
    page_rows: usize,
}

impl GridPage {
    pub fn from_prepared(prepared: PreparedPage, schema: Option<&TableSchema>) -> Self {
        let key_lookup = schema
            .map(|schema| grid::build_column_key_lookup(&schema.columns, &schema.foreign_keys));
        let columns: Vec<GridColumn> = prepared
            .columns
            .iter()
            .map(|column| {
                let mut meta = GridColumn::new(column.name.clone(), column.type_name.clone());
                if let Some(meta_entry) = key_lookup
                    .as_ref()
                    .and_then(|lookup| lookup.get(&column.name))
                {
                    meta.is_primary_key = meta_entry.is_primary_key;
                    meta.foreign_key = meta_entry.foreign_key.clone();
                }
                meta
            })
            .collect();
        let page_rows = prepared.cells.first().map_or(0, Vec::len);
        let cells: Vec<Vec<UiCell>> = prepared
            .cells
            .into_iter()
            .map(|column| {
                column
                    .into_iter()
                    .map(|cell| match cell {
                        PreparedCell::Null => UiCell {
                            raw: None,
                            display: None,
                        },
                        PreparedCell::Same(raw) => {
                            let raw: Rc<str> = Rc::from(raw);
                            UiCell {
                                raw: Some(raw),
                                display: None,
                            }
                        }
                        PreparedCell::Formatted { raw, display } => UiCell {
                            raw: Some(Rc::from(raw)),
                            display: Some(Rc::from(display)),
                        },
                    })
                    .collect()
            })
            .collect();
        let truncated: HashSet<u64> = prepared
            .truncated
            .iter()
            .map(|&[row, col]| cell_key(row as usize, col as usize))
            .collect();
        let mut row_ids = String::with_capacity(page_rows * ROW_ID_LEN);
        for row in 0..page_rows {
            write_hex8(&mut row_ids, row);
        }
        Self {
            offset: prepared.offset,
            limit: prepared.limit,
            elapsed_ms: prepared.elapsed_ms,
            row_count: prepared.row_count,
            has_more: prepared.has_more,
            columns,
            numeric: Rc::from(prepared.numeric),
            boolean: Rc::from(prepared.boolean),
            truncated,
            cells,
            row_ids: row_ids.into_boxed_str(),
            page_rows,
        }
    }

    pub fn page_rows(&self) -> usize {
        self.page_rows
    }

    pub fn column_count(&self) -> usize {
        self.cells.len()
    }

    pub fn row_id(&self, row: usize) -> &str {
        let start = row * ROW_ID_LEN;
        &self.row_ids[start..start + ROW_ID_LEN]
    }

    pub fn cell(&self, row: usize, col: usize) -> Option<&UiCell> {
        self.cells.get(col)?.get(row)
    }

    pub fn raw(&self, row: usize, col: usize) -> Option<&str> {
        self.cell(row, col)?.raw()
    }

    pub fn display(&self, row: usize, col: usize) -> Option<&Rc<str>> {
        self.cell(row, col)?.display()
    }

    pub fn is_truncated(&self, row: usize, col: usize) -> bool {
        self.truncated.contains(&cell_key(row, col))
    }

    pub fn auto_fit_width(&self, col: usize, meta: &GridColumn) -> f32 {
        grid::auto_fit_column_width_from(meta, self.page_rows, 100, |row| self.raw(row, col))
    }

    /// Append a later page's rows to this window. Returns `false` (leaving the
    /// page untouched) when the incoming page does not continue this window's
    /// offset or its columns differ.
    pub fn append(&mut self, prepared: PreparedPage) -> bool {
        if prepared.offset != self.offset + self.page_rows as u64 {
            return false;
        }
        if self.columns.len() != prepared.columns.len()
            || prepared.cells.len() != self.columns.len()
            || self
                .columns
                .iter()
                .zip(prepared.columns.iter())
                .any(|(existing, incoming)| {
                    existing.name != incoming.name || existing.type_name != incoming.type_name
                })
        {
            return false;
        }
        let row_offset = self.page_rows;
        let added_rows = prepared.cells.first().map_or(0, Vec::len);
        let converted: Vec<Vec<UiCell>> = prepared
            .cells
            .into_iter()
            .map(|column| {
                column
                    .into_iter()
                    .map(|cell| match cell {
                        PreparedCell::Null => UiCell {
                            raw: None,
                            display: None,
                        },
                        PreparedCell::Same(raw) => {
                            let raw: Rc<str> = Rc::from(raw);
                            UiCell {
                                raw: Some(raw),
                                display: None,
                            }
                        }
                        PreparedCell::Formatted { raw, display } => UiCell {
                            raw: Some(Rc::from(raw)),
                            display: Some(Rc::from(display)),
                        },
                    })
                    .collect()
            })
            .collect();
        for (target, extra) in self.cells.iter_mut().zip(converted) {
            target.extend(extra);
        }
        for &[row, col] in &prepared.truncated {
            let row = row as usize;
            let col = col as usize;
            if row < added_rows && col < self.columns.len() {
                self.truncated.insert(cell_key(row_offset + row, col));
            }
        }
        let mut row_ids = String::from(std::mem::take(&mut self.row_ids));
        row_ids.reserve(added_rows * ROW_ID_LEN);
        for row in row_offset..row_offset + added_rows {
            write_hex8(&mut row_ids, row);
        }
        self.row_ids = row_ids.into_boxed_str();
        self.page_rows = row_offset + added_rows;
        self.has_more = prepared.has_more;
        self.elapsed_ms = prepared.elapsed_ms;
        self.row_count = self.row_count.saturating_add(prepared.row_count);
        true
    }
}

// ---------------------------------------------------------------------------
// Async slots
// ---------------------------------------------------------------------------

pub struct PageFetch {
    pub tab_id: String,
    /// Whether this fetch appends to the current page instead of replacing it.
    pub append: bool,
    pub result: Result<PreparedPage, CommandError>,
}

pub struct SchemaFetch {
    pub tab_id: String,
    pub result: Result<TableSchema, CommandError>,
}

pub struct ExportFetch {
    pub tab_id: String,
    pub result: Result<ExportResult, CommandError>,
}

pub struct EditFetch {
    pub tab_id: String,
    pub key: u64,
    /// New cell text value after a successful edit; `None` means SQL `NULL`.
    pub value: Option<String>,
    pub result: Result<u64, CommandError>,
}

/// Element key for the inline cell editor at `(row, col)`.
pub fn cell_editor_key(row: usize, col: usize) -> String {
    format!("cell-editor-{row}-{col}")
}

/// Which inline editor is open for the active cell.
pub enum CellEditorKind {
    /// Plain single-line text editor (most column types, and the fallback for
    /// unparseable date/timestamp values such as `infinity` or BC dates).
    Text(Box<TextEdit>),
    /// Calendar-backed `date` editor.
    Date(DateFieldState),
    /// Date + time editor; the second field is the original timezone offset
    /// suffix (for example `+01` or `+05:30`) re-appended when serializing.
    DateTime(DateTimeFieldState, Option<String>),
}

/// Inline editor state for one Data-tab grid cell.
pub struct CellEditor {
    pub row: usize,
    pub col: usize,
    pub kind: CellEditorKind,
    /// Raw cell text when editing began (`None` for SQL `NULL`).
    pub original: Option<String>,
    /// Whether the date/date-time editor's value was changed by the user.
    pub dirty: bool,
}

impl CellEditor {
    /// Whether the date/date-time calendar popover is currently open.
    pub fn picker_open(&self) -> bool {
        match &self.kind {
            CellEditorKind::Text(_) => false,
            CellEditorKind::Date(state) => state.is_picker_open(),
            CellEditorKind::DateTime(state, _) => state.is_picker_open(),
        }
    }
}

// ---------------------------------------------------------------------------
// Data tab state
// ---------------------------------------------------------------------------

pub struct DataTabState {
    pub tab_id: String,
    pub session_id: Uuid,
    pub table: TableRef,
    pub grid: TableState,
    pub grid_key: String,
    pub columns: Vec<GridColumn>,
    pub page: Option<GridPage>,
    pub loading: bool,
    /// An append fetch (auto-pagination) is in flight; the current page stays visible.
    pub loading_more: bool,
    pub error: Option<DisplayError>,
    pub page_size: u32,
    pub offset: u64,
    /// Active sort columns in the order they were activated (first wins).
    pub sort: Vec<SortSpec>,
    pub filter: TextEdit,
    pub filter_applied: String,
    pub filter_due: Option<f64>,
    pub wake_key: WakeKey,
    pub page_size_select: SelectState,
    pub selection: Option<GridCoordinate>,
    pub inspect: Option<GridCoordinate>,
    pub inspector_width: f32,
    pub inspector_drag_start: Option<f32>,
    pub schema_info: Option<TableSchema>,
    pub schema_loaded: bool,
    pub export_menu: MenuState,
    pub exporting: bool,
    pub export_notice: Option<ExportNotice>,
    pub export_error: Option<DisplayError>,
    pub copied_until: Option<f64>,
    pub copied_wake: WakeKey,
    pub last_copied: Option<String>,
    pub inspector_copied: bool,
    pub grid_height: f32,
    pub pref_key: String,
    pub columns_applied: bool,
    pub demo: bool,
    pub pending_cells: HashSet<u64>,
    /// Optimistic cell text overrides: `None` = SQL `NULL`.
    pub cell_overrides: HashMap<u64, Option<String>>,
    pub cell_edit_error: Option<DisplayError>,
    /// Inline cell editor for the Data grid, when active.
    pub editing: Option<CellEditor>,
    /// Fallback editor state used by date/date-time field lenses after the
    /// editor has just been committed/removed while its segment still reports
    /// a focus-loss event during the same commit.
    pub editor_date_fallback: DateFieldState,
    pub editor_datetime_fallback: DateTimeFieldState,
    pub page_task: Latest<PageFetch>,
    pub schema_task: Latest<SchemaFetch>,
    pub export_task: Latest<ExportFetch>,
    pub edit_task: Latest<EditFetch>,
}

impl DataTabState {
    pub fn new(
        tab_id: String,
        session_id: Uuid,
        table: TableRef,
        demo: bool,
        waker: Option<&Waker>,
    ) -> Self {
        let grid_key = format!("data-grid-{tab_id}");
        let pref_key = format!("{}.{}", table.schema, table.name);
        let wake_key = WakeKey::new(NEXT_WAKE_KEY.fetch_add(1, Ordering::Relaxed));
        let copied_wake = WakeKey::new(NEXT_WAKE_KEY.fetch_add(1, Ordering::Relaxed));
        let mut state = Self {
            tab_id,
            session_id,
            table,
            grid: TableState::new().key(grid_key.clone()),
            grid_key,
            columns: Vec::new(),
            page: None,
            loading: true,
            loading_more: false,
            error: None,
            page_size: DEFAULT_LIMITS.max_rows as u32,
            offset: 0,
            sort: Vec::new(),
            filter: TextEdit::default(),
            filter_applied: String::new(),
            filter_due: None,
            wake_key,
            page_size_select: SelectState::default(),
            selection: None,
            inspect: None,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
            inspector_drag_start: None,
            schema_info: None,
            schema_loaded: false,
            export_menu: MenuState::new(),
            exporting: false,
            export_notice: None,
            export_error: None,
            copied_until: None,
            copied_wake,
            last_copied: None,
            inspector_copied: false,
            grid_height: 480.0,
            pref_key,
            columns_applied: false,
            demo,
            pending_cells: HashSet::new(),
            cell_overrides: HashMap::new(),
            cell_edit_error: None,
            editing: None,
            editor_date_fallback: DateFieldState::empty(),
            editor_datetime_fallback: DateTimeFieldState::empty(),
            page_task: Latest::default(),
            schema_task: Latest::default(),
            export_task: Latest::default(),
            edit_task: Latest::default(),
        };
        if let Some(waker) = waker {
            state.attach_waker(waker);
        }
        state
    }

    pub fn attach_waker(&mut self, waker: &Waker) {
        self.page_task.set_waker(waker.clone());
        self.schema_task.set_waker(waker.clone());
        self.export_task.set_waker(waker.clone());
        self.edit_task.set_waker(waker.clone());
    }

    pub fn row_count(&self) -> usize {
        self.page.as_ref().map_or(0, GridPage::page_rows)
    }

    pub fn page_size_choices(&self) -> Vec<u32> {
        page_size_options(DEFAULT_LIMITS.max_rows as u32)
    }

    pub fn current_cell_text(&self, row: usize, col: usize) -> Option<String> {
        let page = self.page.as_ref()?;
        let key = cell_key(row, col);
        if let Some(override_value) = self.cell_overrides.get(&key) {
            return override_value.clone();
        }
        page.raw(row, col).map(str::to_string)
    }

    pub fn range_label(&self) -> String {
        let Some(page) = self.page.as_ref() else {
            return t!("grid.range.loading").to_string();
        };
        let count = page.page_rows();
        if count == 0 {
            return t!("grid.range.empty").to_string();
        }
        let start = page.offset + 1;
        let end = page.offset + count as u64;
        let start = crate::tokens::format_integer(start as i64);
        let end = crate::tokens::format_integer(end as i64);
        if page.has_more {
            tf!("grid.range.rows_more", start = start, end = end)
        } else {
            tf!("grid.range.rows", start = start, end = end)
        }
    }

    pub fn inspector_value(&self) -> Option<(GridColumn, usize, Option<String>, bool)> {
        let inspect = self.inspect?;
        let page = self.page.as_ref()?;
        let column = self.columns.get(inspect.col)?.clone();
        let truncated = page.is_truncated(inspect.row, inspect.col);
        Some((
            column,
            inspect.row,
            self.current_cell_text(inspect.row, inspect.col),
            truncated,
        ))
    }

    /// Shared editability rules for the cell at `(row, col)`: page loaded,
    /// schema loaded, editable table kind, non-empty primary key, column
    /// present in the schema and not generated, cell not server-truncated, and
    /// every primary key cell present and not truncated. Session access mode
    /// is checked by the caller.
    fn editable_schema_column(&self, row: usize, col: usize) -> Option<&ColumnInfo> {
        let page = self.page.as_ref()?;
        let meta = self.columns.get(col)?;
        let schema = self.schema_info.as_ref()?;
        if !grid::is_editable_table_kind(Some(schema.table.kind)) {
            return None;
        }
        if schema.primary_key.is_empty() {
            return None;
        }
        let schema_column = schema
            .columns
            .iter()
            .find(|column| column.name == meta.name)?;
        if schema_column.generated.is_some() {
            return None;
        }
        if page.is_truncated(row, col) {
            return None;
        }
        for primary_key_name in &schema.primary_key {
            let key_col = self
                .columns
                .iter()
                .position(|c| &c.name == primary_key_name)?;
            self.current_cell_text(row, key_col)?;
            if page.is_truncated(row, key_col) {
                return None;
            }
        }
        Some(schema_column)
    }

    /// Whether the current view can be turned into an editor query.
    pub fn can_open_query(&self) -> bool {
        self.schema_loaded && !self.columns.is_empty()
    }

    /// SQL for the current view, built from the applied filter, sort and paging.
    pub fn editor_sql(&self, dialect: SqlDialect) -> Result<String, db_core::DbError> {
        let mut request = page_rows_request(self, self.offset);
        // A settled page may hold more rows than one fetch (auto-pagination);
        // while loading, describe the fetch in flight instead.
        if !self.loading
            && let Some(page) = self.page.as_ref().filter(|p| p.offset == self.offset)
        {
            request.limit = page.limit.max(page.page_rows() as u32);
        }
        let columns: Vec<String> = self.columns.iter().map(|c| c.name.clone()).collect();
        let primary_key = self
            .schema_info
            .as_ref()
            .map_or(&[][..], |schema| schema.primary_key.as_slice());
        db_core::editor_rows_sql(dialect, &request, &columns, primary_key)
    }

    /// Whether a boolean cell can be toggled inline (existing toggle path).
    pub fn can_edit_boolean(&self, row: usize, col: usize) -> bool {
        let Some(page) = self.page.as_ref() else {
            return false;
        };
        if !page.boolean.get(col).copied().unwrap_or(false) {
            return false;
        }
        let Some(schema_column) = self.editable_schema_column(row, col) else {
            return false;
        };
        grid::is_boolean_type_name(Some(&schema_column.data_type))
    }

    /// Whether a cell can be edited with the inline text/date editor.
    /// Boolean columns keep the toggle behaviour and `bytea`/array columns are
    /// excluded from inline text editing.
    pub fn can_edit_cell(&self, row: usize, col: usize) -> bool {
        let Some(schema_column) = self.editable_schema_column(row, col) else {
            return false;
        };
        if grid::is_inline_text_excluded_type_name(&schema_column.data_type) {
            return false;
        }
        if grid::is_boolean_type_name(Some(&schema_column.data_type)) {
            return false;
        }
        true
    }

    /// The inline editor at `(row, col)`, if that cell is the one being edited.
    pub fn editing_at(&self, row: usize, col: usize) -> Option<&CellEditor> {
        self.editing
            .as_ref()
            .filter(|editor| editor.row == row && editor.col == col)
    }

    /// Whether the open inline editor's date/time calendar popover is showing.
    pub fn editing_picker_open(&self) -> bool {
        self.editing.as_ref().is_some_and(CellEditor::picker_open)
    }
}

// ---------------------------------------------------------------------------
// Inline editor parsing / value serialization
// ---------------------------------------------------------------------------

/// Parsed timestamp cell value plus the original timezone offset suffix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTimestamp {
    pub value: DateTimeValue,
    pub suffix: String,
}

impl ParsedTimestamp {
    pub fn serialize(&self) -> String {
        serialize_timestamp(self.value, &self.suffix)
    }
}

/// Serialize a date-time as `YYYY-MM-DD HH:MM:SS<suffix>`.
pub fn serialize_timestamp(value: DateTimeValue, suffix: &str) -> String {
    let date = value.date();
    let time = value.time();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}{suffix}",
        date.year(),
        date.month(),
        date.day(),
        time.hour(),
        time.minute(),
        time.second(),
    )
}

fn parse_u8_part(raw: &str) -> Option<u8> {
    if raw.is_empty() || raw.len() > 2 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u8>().ok()
}

/// Parse `YYYY-MM-DD HH:MM[:SS[.ffffff]][+TZ]` (also accepting a `T` date/time
/// separator). Returns `None` for values the datetime field cannot represent
/// (for example `infinity` or BC dates), which fall back to plain text editing.
pub fn parse_timestamp_text(raw: &str) -> Option<ParsedTimestamp> {
    let trimmed = raw.trim();
    let (date_part, rest) = trimmed
        .split_once('T')
        .or_else(|| trimmed.split_once(' '))?;
    let date = DateValue::parse(date_part)?;
    let (time_part, suffix) = match rest.find(['+', '-']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if !suffix.is_empty() {
        let rest_zone = suffix.strip_prefix(['+', '-'])?;
        if rest_zone.is_empty() || !rest_zone.bytes().all(|b| b.is_ascii_digit() || b == b':') {
            return None;
        }
    }
    let (clock, fraction) = match time_part.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (time_part, None),
    };
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let mut parts = clock.split(':');
    let hour = parse_u8_part(parts.next()?)?;
    let minute = parse_u8_part(parts.next()?)?;
    let second = match parts.next() {
        Some(raw_second) => parse_u8_part(raw_second)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    let time = TimeValue::new(hour, minute, second)?;
    Some(ParsedTimestamp {
        value: DateTimeValue::new(date, time),
        suffix: suffix.to_string(),
    })
}

fn date_editor_update(
    state: &DateFieldState,
    original: Option<&str>,
    dirty: bool,
) -> Option<grid::CellUpdateValue> {
    if !dirty {
        return None;
    }
    let original_normalized = original
        .and_then(DateValue::parse)
        .map(|date| date.format(DateOrder::Ymd));
    let next = state.value().map(|date| date.format(DateOrder::Ymd));
    if next == original_normalized {
        return None;
    }
    Some(match next {
        Some(text) => grid::CellUpdateValue::Text(text),
        None => grid::CellUpdateValue::Null,
    })
}

fn datetime_editor_update(
    state: &DateTimeFieldState,
    suffix: Option<&str>,
    original: Option<&str>,
    dirty: bool,
) -> Option<grid::CellUpdateValue> {
    if !dirty {
        return None;
    }
    let original_normalized = original
        .and_then(parse_timestamp_text)
        .map(|parsed| parsed.serialize());
    let next = state
        .value()
        .map(|value| serialize_timestamp(value, suffix.unwrap_or("")));
    if next == original_normalized {
        return None;
    }
    Some(match next {
        Some(text) => grid::CellUpdateValue::Text(text),
        None => grid::CellUpdateValue::Null,
    })
}

/// Build the initial inline editor for a cell based on its schema type.
fn build_cell_editor(
    row: usize,
    col: usize,
    data_type: &str,
    original: Option<String>,
) -> CellEditor {
    let trimmed_type = data_type.trim();
    let kind = if grid::is_date_type_name(Some(trimmed_type)) {
        match original.as_deref() {
            None => CellEditorKind::Date(DateFieldState::empty()),
            Some(text) => match DateValue::parse(text) {
                Some(date) => CellEditorKind::Date(DateFieldState::new(Some(date))),
                None => CellEditorKind::Text(Box::new(text_editor(text))),
            },
        }
    } else if grid::is_timestamp_type_name(Some(trimmed_type)) {
        match original.as_deref() {
            None => CellEditorKind::DateTime(DateTimeFieldState::empty(), None),
            Some(text) => match parse_timestamp_text(text) {
                Some(parsed) => CellEditorKind::DateTime(
                    DateTimeFieldState::new(Some(parsed.value)),
                    Some(parsed.suffix),
                ),
                None => CellEditorKind::Text(Box::new(text_editor(text))),
            },
        }
    } else {
        CellEditorKind::Text(Box::new(text_editor(original.as_deref().unwrap_or(""))))
    };
    CellEditor {
        row,
        col,
        kind,
        original,
        dirty: false,
    }
}

fn text_editor(text: &str) -> TextEdit {
    let mut edit = TextEdit::new(text);
    edit.set_selection(0, text.len());
    edit.focused = true;
    edit
}

// ---------------------------------------------------------------------------
// Structure tab state
// ---------------------------------------------------------------------------

pub struct StructureTabState {
    pub tab_id: String,
    pub session_id: Uuid,
    pub table: TableRef,
    pub schema: Option<TableSchema>,
    pub loading: bool,
    pub error: Option<DisplayError>,
    pub demo: bool,
    pub task: Latest<SchemaFetch>,
}

impl StructureTabState {
    pub fn new(
        tab_id: String,
        session_id: Uuid,
        table: TableRef,
        demo: bool,
        waker: Option<&Waker>,
    ) -> Self {
        let state = Self {
            tab_id,
            session_id,
            table,
            schema: None,
            loading: true,
            error: None,
            demo,
            task: Latest::default(),
        };
        if let Some(waker) = waker {
            state.task.set_waker(waker.clone());
        }
        state
    }

    pub fn attach_waker(&mut self, waker: &Waker) {
        self.task.set_waker(waker.clone());
    }
}

// ---------------------------------------------------------------------------
// AppState integration
// ---------------------------------------------------------------------------

enum DataChange {
    Page(String, bool, Result<PreparedPage, CommandError>),
    Schema(String, Result<TableSchema, CommandError>),
    Export(String, Result<ExportResult, CommandError>),
    Edit(String, u64, Option<String>, Result<u64, CommandError>),
}

enum StructureChange {
    Schema(String, Result<TableSchema, CommandError>),
}

impl AppState {
    pub fn data_tab(&self, tab_id: &str) -> Option<&DataTabState> {
        self.data_tabs.get(tab_id)
    }

    pub fn data_tab_mut(&mut self, tab_id: &str) -> Option<&mut DataTabState> {
        self.data_tabs.get_mut(tab_id)
    }

    pub fn structure_tab(&self, tab_id: &str) -> Option<&StructureTabState> {
        self.structure_tabs.get(tab_id)
    }

    /// Create state for Data/Structure/SQL tabs of the active session that
    /// don't have it yet and start their initial fetches.
    pub(crate) fn ensure_tab_states(&mut self) -> bool {
        let Some(session) = self.conn.active_session else {
            return false;
        };
        let active_id = self.tabs.active_id(session).map(str::to_owned);
        let specs: Vec<(String, TabKind, Option<TableRef>, Option<String>)> = self
            .tabs
            .tabs(session)
            .iter()
            .map(|tab| (tab.id.clone(), tab.kind, tab.table.clone(), tab.sql.clone()))
            .collect();
        let mut created = Vec::new();
        for (tab_id, kind, table, sql) in specs {
            match kind {
                TabKind::Data if !self.data_tabs.contains_key(&tab_id) => {
                    let Some(table) = table else { continue };
                    let state = DataTabState::new(
                        tab_id.clone(),
                        session,
                        table,
                        self.demo_mode,
                        self.waker.as_ref(),
                    );
                    self.data_tabs.insert(tab_id.clone(), state);
                    created.push((tab_id, kind));
                }
                TabKind::Structure if !self.structure_tabs.contains_key(&tab_id) => {
                    let Some(table) = table else { continue };
                    let state = StructureTabState::new(
                        tab_id.clone(),
                        session,
                        table,
                        self.demo_mode,
                        self.waker.as_ref(),
                    );
                    self.structure_tabs.insert(tab_id.clone(), state);
                    created.push((tab_id, kind));
                }
                TabKind::Sql if !self.sql_tabs.contains_key(&tab_id) => {
                    let mut state = crate::sql_tab::SqlTabState::new(
                        tab_id.clone(),
                        session,
                        sql.unwrap_or_default(),
                        self.prefs.sql_split,
                        self.demo_mode,
                        self.waker.as_ref(),
                    );
                    state.focus_pending = active_id.as_deref() == Some(tab_id.as_str());
                    self.sql_tabs.insert(tab_id.clone(), state);
                    created.push((tab_id, kind));
                }
                _ => {}
            }
        }
        for (tab_id, kind) in &created {
            match kind {
                TabKind::Data => {
                    self.data_fetch_page(tab_id);
                    self.data_fetch_schema(tab_id);
                }
                TabKind::Structure => self.structure_fetch(tab_id),
                _ => {}
            }
        }
        !created.is_empty()
    }

    pub fn data_fetch_page(&mut self, tab_id: &str) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        let offset = state.offset;
        self.start_page_fetch(tab_id, offset, false);
    }

    /// Fetch the next page and append it to the loaded window (auto-pagination).
    /// No-op when disabled, already loading, exhausted, or at the row cap.
    pub fn data_load_more(&mut self, tab_id: &str) {
        if !self.grid_prefs.prefs().auto_paginate {
            return;
        }
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        if state.loading || state.loading_more {
            return;
        }
        let Some(page) = state.page.as_ref() else {
            return;
        };
        if !page.has_more || page.page_rows() == 0 || page.page_rows() >= AUTO_PAGINATE_MAX_ROWS {
            return;
        }
        let offset = page.offset + page.page_rows() as u64;
        self.start_page_fetch(tab_id, offset, true);
    }

    fn start_page_fetch(&mut self, tab_id: &str, offset: u64, append: bool) {
        let core = Arc::clone(&self.core);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        let req = page_rows_request(state, offset);
        let session_id = state.session_id;
        let demo = state.demo;
        let tab_id_owned = state.tab_id.clone();
        if demo {
            let demo_req = req.clone();
            bridge::run_latest_sync(
                &state.page_task,
                (tab_id_owned, demo_req, append),
                move |(tab, req, append)| PageFetch {
                    tab_id: tab,
                    append,
                    result: Ok(PreparedPage::from_rows_page(demo_rows_page(&req))),
                },
            );
        } else {
            bridge::run_latest(
                &state.page_task,
                (tab_id_owned, core, session_id, req, append),
                move |(tab, core, session_id, req, append)| async move {
                    let result = service::table_rows(&core, session_id, &req)
                        .await
                        .map(PreparedPage::from_rows_page);
                    PageFetch {
                        tab_id: tab,
                        append,
                        result,
                    }
                },
            );
        }
        state.error = None;
        if append {
            state.loading_more = true;
        } else {
            state.loading = true;
            state.loading_more = false;
        }
    }

    pub fn data_fetch_schema(&mut self, tab_id: &str) {
        let core = Arc::clone(&self.core);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        let table = state.table.clone();
        let session_id = state.session_id;
        let demo = state.demo;
        let tab_id_owned = state.tab_id.clone();
        if demo {
            let demo_table = table.clone();
            bridge::run_latest_sync(
                &state.schema_task,
                (tab_id_owned, demo_table),
                move |(tab, table)| SchemaFetch {
                    tab_id: tab,
                    result: Ok(demo_table_schema(&table)),
                },
            );
        } else {
            bridge::run_latest(
                &state.schema_task,
                (tab_id_owned, core, session_id, table),
                move |(tab, core, session_id, table)| async move {
                    let result = service::table_schema(&core, session_id, &table).await;
                    SchemaFetch {
                        tab_id: tab,
                        result,
                    }
                },
            );
        }
    }

    pub fn structure_fetch(&mut self, tab_id: &str) {
        let core = Arc::clone(&self.core);
        let Some(state) = self.structure_tabs.get_mut(tab_id) else {
            return;
        };
        let table = state.table.clone();
        let session_id = state.session_id;
        let demo = state.demo;
        let tab_id_owned = state.tab_id.clone();
        if demo {
            let demo_table = table.clone();
            bridge::run_latest_sync(
                &state.task,
                (tab_id_owned, demo_table),
                move |(tab, table)| SchemaFetch {
                    tab_id: tab,
                    result: Ok(demo_table_schema(&table)),
                },
            );
        } else {
            bridge::run_latest(
                &state.task,
                (tab_id_owned, core, session_id, table),
                move |(tab, core, session_id, table)| async move {
                    let result = service::table_schema(&core, session_id, &table).await;
                    SchemaFetch {
                        tab_id: tab,
                        result,
                    }
                },
            );
        }
        state.loading = true;
        state.error = None;
    }

    /// Refresh the visible Data page (F5 / toolbar refresh) and its schema metadata.
    pub fn data_refresh(&mut self, tab_id: &str) {
        self.data_commit_edit(tab_id);
        self.data_fetch_page(tab_id);
        self.data_fetch_schema(tab_id);
    }

    pub fn structure_refresh(&mut self, tab_id: &str) {
        self.structure_fetch(tab_id);
    }

    pub fn data_prev_page(&mut self, tab_id: &str) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        let Some(page) = state.page.as_ref() else {
            return;
        };
        if state.loading || state.loading_more || page.offset == 0 {
            return;
        }
        let offset = page.offset.saturating_sub(state.page_size as u64);
        self.data_commit_edit(tab_id);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.offset = offset;
        self.data_fetch_page(tab_id);
    }

    pub fn data_next_page(&mut self, tab_id: &str) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        if state.loading || state.loading_more {
            return;
        }
        let Some(page) = state.page.as_ref() else {
            return;
        };
        if !page.has_more || page.page_rows() == 0 {
            return;
        }
        let offset = page.offset + page.page_rows() as u64;
        self.data_commit_edit(tab_id);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.offset = offset;
        self.data_fetch_page(tab_id);
    }

    pub fn data_set_page_size(&mut self, tab_id: &str, size: u32) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        if size == 0 || state.page_size == size || !is_valid_page_size(size) {
            return;
        }
        self.data_commit_edit(tab_id);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.page_size = size;
        state.offset = 0;
        self.data_fetch_page(tab_id);
    }

    pub fn data_filter_changed(&mut self, tab_id: &str, tx: &mut Tx) {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        let trimmed = state.filter.text.trim().to_string();
        let wake_key = state.wake_key;
        if trimmed == state.filter_applied {
            state.filter_due = None;
            tx.cancel_wake(wake_key);
            return;
        }
        let due = tx.clock() + 0.3;
        state.filter_due = Some(due);
        tx.wake_after_key(wake_key, Duration::from_millis(300));
    }

    pub fn data_filter_apply_now(&mut self, tab_id: &str) {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        let trimmed = state.filter.text.trim().to_string();
        state.filter_due = None;
        if trimmed == state.filter_applied {
            return;
        }
        state.filter_applied = trimmed;
        state.offset = 0;
        self.data_commit_edit(tab_id);
        self.data_fetch_page(tab_id);
    }

    pub fn data_filter_clear(&mut self, tab_id: &str, tx: &mut Tx) {
        if let Some(state) = self.data_tabs.get_mut(tab_id) {
            state.filter.replace_text("");
            state.filter_due = None;
            tx.cancel_wake(state.wake_key);
        }
        self.data_filter_apply_now(tab_id);
    }

    /// Cycle one column through ascending, descending and unsorted, keeping the
    /// sorts of the other columns.
    pub fn data_sort_click(&mut self, tab_id: &str, column_id: &str, tx: &mut Tx) {
        self.data_commit_edit(tab_id);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        let Some(col_index) = column_index_from_id(column_id) else {
            return;
        };
        let Some(meta) = state.columns.get(col_index).cloned() else {
            return;
        };
        // The table widget tracks a single sort column only; ours live in
        // `state.sort` and are drawn by the header cells.
        state.grid.clear_sort();
        cycle_sort(&mut state.sort, meta.name);
        state.offset = 0;
        tx.instant();
        self.data_fetch_page(tab_id);
    }

    pub fn data_select_cell(&mut self, tab_id: &str, row: usize, col: usize) {
        self.grid_select_cell(&GridOwner::Data(tab_id.to_string()), row, col);
    }

    pub fn data_open_inspector(&mut self, tab_id: &str, row: usize, col: usize) {
        self.grid_open_inspector(&GridOwner::Data(tab_id.to_string()), row, col);
    }

    pub fn data_close_inspector(&mut self, tab_id: &str) {
        self.grid_close_inspector(&GridOwner::Data(tab_id.to_string()));
    }

    pub fn data_close_inspector_active(&mut self) -> bool {
        self.grid_close_active_inspector()
    }

    pub fn data_copy_selected(&mut self, tab_id: &str, tx: &mut Tx) -> bool {
        self.grid_copy_selected(&GridOwner::Data(tab_id.to_string()), tx)
    }

    pub fn data_copy_inspector_value(&mut self, tab_id: &str, tx: &mut Tx) -> bool {
        self.grid_copy_inspector_value(&GridOwner::Data(tab_id.to_string()), tx)
    }

    pub fn data_move_selection(
        &mut self,
        tab_id: &str,
        key: GridNavKey,
        ctrl_or_meta: bool,
        tx: &mut Tx,
    ) -> bool {
        self.grid_move_selection(&GridOwner::Data(tab_id.to_string()), key, ctrl_or_meta, tx)
    }

    /// Key preview for the Data grid: shared cell navigation, inspector, copy,
    /// Escape and inline boolean toggling.
    pub fn data_key_preview(&mut self, tab_id: &str, ev: &KeyEvent, tx: &mut Tx) -> bool {
        self.grid_key_preview(&GridOwner::Data(tab_id.to_string()), ev, tx)
    }

    /// Open the current view's query in a new SQL tab without running it.
    pub fn data_open_query(&mut self, tab_id: &str) -> bool {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return false;
        };
        if !state.can_open_query() {
            return false;
        }
        let session_id = state.session_id;
        let dialect = self
            .conn
            .session(session_id)
            .map(|session| session.kind.dialect())
            .unwrap_or(SqlDialect::Postgres);
        match state.editor_sql(dialect) {
            Ok(sql) => {
                self.tabs.new_sql_tab(session_id, Some(sql), None, true);
                true
            }
            Err(err) => {
                let cause = err.to_string();
                let message = tf!("grid.error.build_query", cause = localize_error(&cause));
                if let Some(state) = self.data_tabs.get_mut(tab_id) {
                    state.error = Some(DisplayError::from_message(message));
                }
                false
            }
        }
    }

    pub fn data_begin_export(&mut self, tab_id: &str, format: ExportFormat, tx: &mut Tx) {
        self.data_commit_edit(tab_id);
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        if state.exporting {
            return;
        }
        state.export_menu.close();
        state.export_error = None;
        state.export_notice = None;
        let table = state.table.clone();
        let (label, ext, filter_label) = match format {
            ExportFormat::Csv => ("CSV", "csv", "CSV"),
            ExportFormat::Json => ("JSON", "json", "JSON"),
        };
        let mut options = rune::FileDialogOptions::new()
            .filter(filter_label, &[ext])
            .confirm_label(t!("grid.export.button"));
        options.title = tf!(
            "grid.export.dialog_title",
            schema = table.schema,
            table = table.name,
            format = label
        );
        options.file_name = Some(format!("{}.{ext}", table.name));
        let tab_id_owned = tab_id.to_string();
        tx.save_file(options, move |s: &mut AppState, result, _tx| {
            s.data_export_chosen(&tab_id_owned, format, result);
        });
    }

    fn data_export_chosen(
        &mut self,
        tab_id: &str,
        format: ExportFormat,
        result: rune::FileDialogResult,
    ) {
        match result {
            Ok(Some(path)) => {
                let core = Arc::clone(&self.core);
                let Some(session_id) = self.data_tabs.get(tab_id).map(|state| state.session_id)
                else {
                    return;
                };
                let dialect = self
                    .conn
                    .session(session_id)
                    .map(|session| session.kind.dialect())
                    .unwrap_or(SqlDialect::Postgres);
                let Some(state) = self.data_tabs.get_mut(tab_id) else {
                    return;
                };
                let sql = match grid::select_all_sql_with(&state.table, dialect) {
                    Ok(sql) => sql,
                    Err(err) => {
                        state.export_error = Some(DisplayError::from_message(tf!(
                            "grid.error.build_export_query",
                            cause = err
                        )));
                        return;
                    }
                };
                let tab_id_owned = state.tab_id.clone();
                state.exporting = true;
                state.export_error = None;
                state.export_notice = None;
                bridge::run_latest(
                    &state.export_task,
                    (tab_id_owned, core, session_id, sql, path),
                    move |(tab, core, session_id, sql, path)| async move {
                        let result =
                            service::query_export_to_path(&core, session_id, &sql, format, &path)
                                .await;
                        ExportFetch {
                            tab_id: tab,
                            result,
                        }
                    },
                );
            }
            Ok(None) => {
                if let Some(state) = self.data_tabs.get_mut(tab_id) {
                    state.exporting = false;
                    state.export_notice = Some(ExportNotice {
                        tone: ExportTone::Info,
                        text: t!("grid.export.cancelled").into(),
                    });
                }
            }
            Err(err) => {
                if let Some(state) = self.data_tabs.get_mut(tab_id) {
                    state.exporting = false;
                    state.export_error = Some(DisplayError::from_message(tf!(
                        "grid.error.save_dialog",
                        cause = err
                    )));
                }
            }
        }
    }

    /// Persist explicit column widths after a resize drag or double-click fit.
    pub fn data_store_width(&mut self, tab_id: &str, column_id: &str, width: f32) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        let Some(col_index) = column_index_from_id(column_id) else {
            return;
        };
        let Some(meta) = state.columns.get(col_index).cloned() else {
            return;
        };
        let pref_key = state.pref_key.clone();
        self.grid_prefs.set_width(&pref_key, &meta.name, width);
        self.grid_prefs.save();
    }

    pub fn data_store_resize_end(&mut self, tab_id: &str, changes: &[(&str, f32)]) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        let pref_key = state.pref_key.clone();
        let mut touched = false;
        for &(column_id, width) in changes {
            let Some(col_index) = column_index_from_id(column_id) else {
                continue;
            };
            let Some(meta) = state.columns.get(col_index) else {
                continue;
            };
            self.grid_prefs.set_width(&pref_key, &meta.name, width);
            touched = true;
        }
        if touched {
            self.grid_prefs.save();
        }
    }

    pub fn data_store_order(&mut self, tab_id: &str) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        let pref_key = state.pref_key.clone();
        let order: Vec<String> = state
            .grid
            .column_order()
            .iter()
            .filter_map(|id| {
                let index = column_index_from_id(id)?;
                state.columns.get(index).map(|meta| meta.name.clone())
            })
            .collect();
        self.grid_prefs.set_order(&pref_key, order);
        self.grid_prefs.save();
    }

    pub fn data_column_fit(&mut self, tab_id: &str, column_id: &str) {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        let Some(col_index) = column_index_from_id(column_id) else {
            return;
        };
        let Some(meta) = state.columns.get(col_index).cloned() else {
            return;
        };
        let Some(page) = state.page.as_ref() else {
            return;
        };
        let width = page.auto_fit_width(col_index, &meta);
        state.grid.set_column_width(column_id.to_string(), width);
        let pref_key = state.pref_key.clone();
        self.grid_prefs.set_width(&pref_key, &meta.name, width);
        self.grid_prefs.save();
    }

    pub fn data_set_color_booleans(&mut self, value: bool) {
        if self.grid_prefs.prefs().color_booleans == value {
            return;
        }
        self.grid_prefs.set_color_booleans(value);
        self.grid_prefs.save();
    }

    pub fn data_set_boolean_toggles(&mut self, value: bool) {
        if self.grid_prefs.prefs().boolean_toggles == value {
            return;
        }
        self.grid_prefs.set_boolean_toggles(value);
        self.grid_prefs.save();
    }

    pub fn data_set_auto_paginate(&mut self, value: bool) {
        if self.grid_prefs.prefs().auto_paginate == value {
            return;
        }
        self.grid_prefs.set_auto_paginate(value);
        self.grid_prefs.save();
    }

    pub fn data_set_grid_lines(&mut self, value: bool) {
        if self.grid_prefs.prefs().grid_lines == value {
            return;
        }
        self.grid_prefs.set_grid_lines(value);
        self.grid_prefs.save();
    }

    pub fn remove_tab_state(&mut self, tab_id: &str) {
        if self
            .tab_menu
            .as_ref()
            .is_some_and(|menu| menu.tab_id == tab_id)
        {
            self.tab_menu = None;
        }
        if matches!(
            &self.query_ui.name_target,
            Some(NameTarget::RenameTab(target) | NameTarget::SaveTab(target)) if target == tab_id
        ) {
            self.close_query_name();
        }
        self.data_tabs.remove(tab_id);
        self.structure_tabs.remove(tab_id);
        if let Some(sql) = self.sql_tabs.remove(tab_id)
            && sql.running
        {
            if sql.demo {
                sql.demo_cancel.store(true, Ordering::SeqCst);
            } else {
                let core = Arc::clone(&self.core);
                let session_id = sql.session_id;
                bridge::spawn(async move {
                    let _ = service::query_cancel(&core, session_id).await;
                });
            }
        }
    }

    /// Open the Structure tab for a referenced table (the FK link target).
    pub fn open_table_structure(&mut self, table: TableRef, estimated_rows: Option<i64>) -> bool {
        self.open_table(TabKind::Structure, table, estimated_rows)
    }

    /// Apply finished async work for Data and Structure tabs. Returns whether
    /// visible state changed.
    pub fn poll_tab_states(&mut self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = self.ensure_tab_states();

        // Debounced filters whose timer came due, and elapsed copy toasts.
        let mut due_filters: Vec<(String, String)> = Vec::new();
        for (tab_id, state) in self.data_tabs.iter_mut() {
            if state.copied_until.is_some_and(|until| now >= until) {
                state.copied_until = None;
                state.inspector_copied = false;
                changed = true;
            }
            if let Some(due) = state.filter_due
                && now >= due
            {
                state.filter_due = None;
                let trimmed = state.filter.text.trim().to_string();
                if trimmed != state.filter_applied {
                    due_filters.push((tab_id.clone(), trimmed));
                }
            }
        }
        for (tab_id, trimmed) in due_filters {
            let Some(state) = self.data_tabs.get_mut(&tab_id) else {
                continue;
            };
            state.filter_applied = trimmed;
            state.offset = 0;
            self.data_fetch_page(&tab_id);
            changed = true;
        }

        let mut data_changes: Vec<DataChange> = Vec::new();
        for (tab_id, state) in self.data_tabs.iter_mut() {
            if let Some(fetch) = state.page_task.take() {
                data_changes.push(DataChange::Page(tab_id.clone(), fetch.append, fetch.result));
            }
            if let Some(fetch) = state.schema_task.take() {
                data_changes.push(DataChange::Schema(tab_id.clone(), fetch.result));
            }
            if let Some(fetch) = state.export_task.take() {
                data_changes.push(DataChange::Export(tab_id.clone(), fetch.result));
            }
            if let Some(fetch) = state.edit_task.take() {
                data_changes.push(DataChange::Edit(
                    tab_id.clone(),
                    fetch.key,
                    fetch.value,
                    fetch.result,
                ));
            }
        }
        let mut structure_changes: Vec<StructureChange> = Vec::new();
        for (tab_id, state) in self.structure_tabs.iter_mut() {
            if let Some(fetch) = state.task.take() {
                structure_changes.push(StructureChange::Schema(tab_id.clone(), fetch.result));
            }
        }

        for change in data_changes {
            changed = true;
            match change {
                DataChange::Page(tab_id, append, result) => {
                    if self.apply_page_fetch(&tab_id, append, result)
                        && let Some(state) = self.data_tabs.get(&tab_id)
                    {
                        let viewport = format!("{}/viewport-scroll-area/viewport", state.grid_key);
                        tx.scroll_to_instant(viewport, 0.0, 0.0);
                    }
                }
                DataChange::Schema(tab_id, result) => self.apply_data_schema(&tab_id, result),
                DataChange::Export(tab_id, result) => self.apply_export_fetch(&tab_id, result),
                DataChange::Edit(tab_id, key, value, result) => {
                    self.apply_edit_fetch(&tab_id, key, value, result)
                }
            }
        }
        for change in structure_changes {
            changed = true;
            match change {
                StructureChange::Schema(tab_id, result) => {
                    self.apply_structure_schema(&tab_id, result)
                }
            }
        }

        if changed {
            tx.instant();
        }
        changed
    }

    /// Apply a finished page fetch. Returns `true` when a replacing fetch loaded
    /// a page and the grid should scroll back to the top.
    fn apply_page_fetch(
        &mut self,
        tab_id: &str,
        append: bool,
        result: Result<PreparedPage, CommandError>,
    ) -> bool {
        if append {
            self.apply_append_page_fetch(tab_id, result);
            return false;
        }
        let pref_key = match self.data_tabs.get(tab_id) {
            Some(state) => state.pref_key.clone(),
            None => return false,
        };
        let saved = self.grid_prefs.table(&pref_key).cloned();
        let session_id = match self.data_tabs.get(tab_id) {
            Some(state) => state.session_id,
            None => return false,
        };
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return false;
        };
        state.loading = false;
        state.loading_more = false;
        match result {
            Ok(prepared) => {
                let page = GridPage::from_prepared(prepared, state.schema_info.as_ref());
                let stats = TabStats {
                    rows: Some(page.row_count),
                    has_more: page.has_more,
                    elapsed_ms: Some(page.elapsed_ms),
                };
                let previous_columns: Vec<GridColumn> = state.columns.clone();
                let new_columns = page.columns.clone();
                let columns_changed = previous_columns.len() != new_columns.len()
                    || previous_columns
                        .iter()
                        .zip(new_columns.iter())
                        .any(|(a, b)| a.name != b.name || a.type_name != b.type_name);
                state.columns = new_columns;
                state.offset = page.offset;
                state.page = Some(page);
                state.error = None;
                state.selection = None;
                state.inspect = None;
                state.inspector_copied = false;
                state.pending_cells.clear();
                state.cell_overrides.clear();
                state.cell_edit_error = None;
                state.editing = None;
                if !state.columns_applied || columns_changed {
                    state.grid = TableState::new().key(state.grid_key.clone());
                    apply_saved_geometry(state, saved.as_ref());
                    state.columns_applied = true;
                }
                self.tabs.set_stats(session_id, tab_id, Some(stats));
                true
            }
            Err(err) => {
                state.error = Some(DisplayError::from_command_error(&err));
                false
            }
        }
    }

    /// Apply a finished append fetch: extend the current page on success (keeping
    /// selection, editor and overrides); on failure or a stale/unaligned reply
    /// keep the existing page. Never scrolls to the top.
    fn apply_append_page_fetch(
        &mut self,
        tab_id: &str,
        result: Result<PreparedPage, CommandError>,
    ) {
        let session_id = match self.data_tabs.get(tab_id) {
            Some(state) => state.session_id,
            None => return,
        };
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.loading_more = false;
        match result {
            Ok(prepared) => {
                let Some(page) = state.page.as_mut() else {
                    return;
                };
                if !page.append(prepared) {
                    return;
                }
                let stats = TabStats {
                    rows: Some(page.row_count),
                    has_more: page.has_more,
                    elapsed_ms: Some(page.elapsed_ms),
                };
                state.offset = page.offset;
                state.error = None;
                self.tabs.set_stats(session_id, tab_id, Some(stats));
            }
            Err(err) => {
                state.error = Some(DisplayError::from_command_error(&err));
            }
        }
    }

    fn apply_data_schema(&mut self, tab_id: &str, result: Result<TableSchema, CommandError>) {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.schema_loaded = true;
        let Ok(schema) = result else {
            return;
        };
        let lookup = grid::build_column_key_lookup(&schema.columns, &schema.foreign_keys);
        if let Some(page) = state.page.as_ref() {
            for (index, column) in page.columns.iter().enumerate() {
                if let Some(meta) = state.columns.get_mut(index)
                    && let Some(entry) = lookup.get(&column.name)
                {
                    meta.is_primary_key = entry.is_primary_key;
                    meta.foreign_key = entry.foreign_key.clone();
                }
            }
        } else {
            // Keep placeholder metadata until the page arrives; page conversion
            // applies the schema again.
            state.columns = schema
                .columns
                .iter()
                .map(|column| {
                    let mut meta =
                        GridColumn::new(column.name.clone(), Some(column.data_type.clone()));
                    if let Some(entry) = lookup.get(&column.name) {
                        meta.is_primary_key = entry.is_primary_key;
                        meta.foreign_key = entry.foreign_key.clone();
                    }
                    meta
                })
                .collect();
        }
        state.schema_info = Some(schema);
    }

    fn apply_structure_schema(&mut self, tab_id: &str, result: Result<TableSchema, CommandError>) {
        let Some(state) = self.structure_tabs.get_mut(tab_id) else {
            return;
        };
        state.loading = false;
        match result {
            Ok(schema) => {
                state.schema = Some(schema);
                state.error = None;
            }
            Err(err) => {
                state.error = Some(DisplayError::from_command_error(&err));
            }
        }
    }

    fn apply_export_fetch(&mut self, tab_id: &str, result: Result<ExportResult, CommandError>) {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.exporting = false;
        match result {
            Ok(export) => {
                state.export_error = None;
                state.export_notice = Some(ExportNotice {
                    tone: ExportTone::Ok,
                    text: tn!(
                        "grid.export.done",
                        export.rows,
                        rows = crate::tokens::format_integer(export.rows as i64),
                        path = export.path
                    ),
                });
            }
            Err(err) => {
                state.export_error = Some(DisplayError::from_command_error(&err));
            }
        }
    }

    fn apply_edit_fetch(
        &mut self,
        tab_id: &str,
        key: u64,
        value: Option<String>,
        result: Result<u64, CommandError>,
    ) {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return;
        };
        state.pending_cells.remove(&key);
        match result {
            Ok(1) => {
                state.cell_overrides.insert(key, value);
                state.cell_edit_error = None;
            }
            Ok(rows_affected) => {
                state.cell_overrides.remove(&key);
                state.cell_edit_error = Some(DisplayError {
                    kind: if rows_affected == 0 {
                        "notFound".into()
                    } else {
                        "error".into()
                    },
                    message: if rows_affected == 0 {
                        t!("grid.error.row_not_found").into()
                    } else {
                        tf!("grid.error.rows_affected", rows = rows_affected)
                    },
                    code: None,
                    detail: None,
                    hint: None,
                    position: None,
                });
            }
            Err(err) => {
                state.cell_overrides.remove(&key);
                let display = DisplayError::from_command_error(&err);
                state.cell_edit_error = Some(if display.kind == "readOnlyViolation" {
                    DisplayError {
                        kind: "readOnlyViolation".into(),
                        message: t!("grid.error.read_only").into(),
                        code: display.code,
                        detail: display.detail,
                        hint: Some(t!("grid.error.read_only_help").into()),
                        position: None,
                    }
                } else {
                    display
                });
            }
        }
    }

    fn data_session_read_write(&self, session_id: Uuid) -> bool {
        self.conn
            .session(session_id)
            .is_some_and(|session| session.access_mode == db_core::AccessMode::ReadWrite)
    }

    /// Start inline editing of an editable Data-tab cell in a read-write
    /// session. Returns `false` when the cell is not editable inline (read-only
    /// session, boolean/bytea/array column, no primary key, truncated, ...).
    pub fn data_begin_edit(&mut self, tab_id: &str, row: usize, col: usize) -> bool {
        let (session_id, can_edit, pending, data_type, original, was_editing) = {
            let Some(state) = self.data_tabs.get(tab_id) else {
                return false;
            };
            let key = cell_key(row, col);
            let Some(schema_column) = state.editable_schema_column(row, col) else {
                return false;
            };
            (
                state.session_id,
                state.can_edit_cell(row, col),
                state.pending_cells.contains(&key),
                schema_column.data_type.clone(),
                state.current_cell_text(row, col),
                state.editing.is_some(),
            )
        };
        if !self.data_session_read_write(session_id) || !can_edit || pending {
            return false;
        }
        if was_editing {
            self.data_commit_edit(tab_id);
        }
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return false;
        };
        state.selection = Some(GridCoordinate::new(row, col));
        state.editing = Some(build_cell_editor(row, col, &data_type, original));
        true
    }

    /// Cancel the open inline editor without saving. Returns whether an editor
    /// was open.
    pub fn data_cancel_edit(&mut self, tab_id: &str) -> bool {
        let Some(state) = self.data_tabs.get_mut(tab_id) else {
            return false;
        };
        state.editing.take().is_some()
    }

    /// Commit the open inline editor: no-op when the value is unchanged,
    /// otherwise run the UPDATE and apply the optimistic override while pending.
    pub fn data_commit_edit(&mut self, tab_id: &str) {
        let prepared = {
            let Some(state) = self.data_tabs.get_mut(tab_id) else {
                return;
            };
            let Some(editor) = state.editing.take() else {
                return;
            };
            let key = cell_key(editor.row, editor.col);
            if state.pending_cells.contains(&key) {
                return;
            }
            let Some(column) = state.columns.get(editor.col) else {
                return;
            };
            let Some(schema_column) = state
                .schema_info
                .as_ref()
                .and_then(|schema| schema.columns.iter().find(|c| c.name == column.name))
            else {
                return;
            };
            let data_type = schema_column.data_type.clone();
            let update = match &editor.kind {
                CellEditorKind::Text(edit) => {
                    grid::text_cell_update(&data_type, &edit.text, editor.original.as_deref())
                }
                CellEditorKind::Date(date) => {
                    date_editor_update(date, editor.original.as_deref(), editor.dirty)
                }
                CellEditorKind::DateTime(date_time, suffix) => datetime_editor_update(
                    date_time,
                    suffix.as_deref(),
                    editor.original.as_deref(),
                    editor.dirty,
                ),
            };
            update.map(|update| (editor.row, editor.col, update))
        };
        if let Some((row, col, update)) = prepared {
            self.start_cell_edit_update(tab_id, row, col, update);
        }
    }

    /// Whether the active tab's inline editor has its calendar popover open.
    pub fn data_editing_picker_open_active(&self) -> bool {
        self.active_tab_id()
            .and_then(|tab_id| self.data_tabs.get(tab_id))
            .is_some_and(DataTabState::editing_picker_open)
    }

    /// Cancel the active Data tab's inline editor (global Escape). Returns
    /// whether an editor was cancelled.
    pub fn data_cancel_editing_active(&mut self, tx: &mut Tx) -> bool {
        let Some(tab_id) = self.active_tab_id().map(str::to_owned) else {
            return false;
        };
        let Some(state) = self.data_tabs.get_mut(&tab_id) else {
            return false;
        };
        if state.editing.take().is_none() {
            return false;
        }
        tx.focus(state.grid_key.clone(), false);
        true
    }

    pub fn cell_editor_text(&mut self, tab_id: &str) -> Option<&mut TextEdit> {
        match &mut self.data_tabs.get_mut(tab_id)?.editing.as_mut()?.kind {
            CellEditorKind::Text(edit) => Some(edit.as_mut()),
            _ => None,
        }
    }

    pub fn cell_editor_date(&mut self, tab_id: &str) -> Option<&mut DateFieldState> {
        match &mut self.data_tabs.get_mut(tab_id)?.editing.as_mut()?.kind {
            CellEditorKind::Date(state) => Some(state),
            _ => None,
        }
    }

    pub fn cell_editor_datetime(&mut self, tab_id: &str) -> Option<&mut DateTimeFieldState> {
        match &mut self.data_tabs.get_mut(tab_id)?.editing.as_mut()?.kind {
            CellEditorKind::DateTime(state, _) => Some(state),
            _ => None,
        }
    }

    /// [`Self::cell_editor_date`] with a harmless fallback when the editor was
    /// already committed/removed (for the field's own focus-loss notification).
    pub fn cell_editor_date_lens(&mut self, tab_id: &str) -> &mut DateFieldState {
        let state = self
            .data_tabs
            .get_mut(tab_id)
            .expect("active data tab state");
        if matches!(
            state.editing.as_ref().map(|editor| &editor.kind),
            Some(CellEditorKind::Date(_))
        ) {
            let Some(CellEditor {
                kind: CellEditorKind::Date(date_state),
                ..
            }) = state.editing.as_mut()
            else {
                unreachable!("checked date editor");
            };
            date_state
        } else {
            &mut state.editor_date_fallback
        }
    }

    /// [`Self::cell_editor_datetime`] with a harmless fallback when the editor
    /// was already committed/removed.
    pub fn cell_editor_datetime_lens(&mut self, tab_id: &str) -> &mut DateTimeFieldState {
        let state = self
            .data_tabs
            .get_mut(tab_id)
            .expect("active data tab state");
        if matches!(
            state.editing.as_ref().map(|editor| &editor.kind),
            Some(CellEditorKind::DateTime(_, _))
        ) {
            let Some(CellEditor {
                kind: CellEditorKind::DateTime(date_time_state, _),
                ..
            }) = state.editing.as_mut()
            else {
                unreachable!("checked datetime editor");
            };
            date_time_state
        } else {
            &mut state.editor_datetime_fallback
        }
    }

    pub fn cell_editor_mark_dirty(&mut self, tab_id: &str) {
        if let Some(editor) = self
            .data_tabs
            .get_mut(tab_id)
            .and_then(|state| state.editing.as_mut())
        {
            editor.dirty = true;
        }
    }

    fn start_cell_edit_update(
        &mut self,
        tab_id: &str,
        row: usize,
        col: usize,
        value: grid::CellUpdateValue,
    ) {
        let core = Arc::clone(&self.core);
        let dialect = {
            let Some(state) = self.data_tabs.get(tab_id) else {
                return;
            };
            self.conn
                .session(state.session_id)
                .map(|session| session.kind.dialect())
                .unwrap_or(SqlDialect::Postgres)
        };
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        let Some(schema) = state.schema_info.as_ref() else {
            return;
        };
        let Some(column) = state.columns.get(col) else {
            return;
        };
        let key = cell_key(row, col);
        if state.pending_cells.contains(&key) {
            return;
        }
        let mut primary_key = Vec::with_capacity(schema.primary_key.len());
        for name in &schema.primary_key {
            let Some(index) = state.columns.iter().position(|entry| &entry.name == name) else {
                return;
            };
            let Some(value) = state.current_cell_text(row, index) else {
                return;
            };
            primary_key.push(grid::CellUpdateKey {
                column: name.clone(),
                value,
            });
        }
        let override_value = match &value {
            grid::CellUpdateValue::Null => None,
            grid::CellUpdateValue::Bool(next) => Some(if *next {
                "true".to_string()
            } else {
                "false".to_string()
            }),
            grid::CellUpdateValue::Text(text) => Some(text.clone()),
        };
        let Ok(sql) = grid::build_cell_update_sql_with(
            &state.table.schema,
            &state.table.name,
            &column.name,
            value,
            &primary_key,
            dialect,
        ) else {
            return;
        };
        let session_id = state.session_id;
        let tab_id_owned = state.tab_id.clone();
        let demo = state.demo;
        let state = self.data_tabs.get_mut(tab_id).expect("state");
        state.pending_cells.insert(key);
        state.cell_edit_error = None;
        state.cell_overrides.insert(key, override_value.clone());
        if demo {
            bridge::run_latest_sync(
                &state.edit_task,
                (tab_id_owned, key, override_value),
                move |(tab, key, value)| EditFetch {
                    tab_id: tab,
                    key,
                    value,
                    result: Ok(1),
                },
            );
        } else {
            bridge::run_latest(
                &state.edit_task,
                (tab_id_owned, core, session_id, sql, key, override_value),
                move |(tab, core, session_id, sql, key, value)| async move {
                    let result = service::query_execute(
                        &core,
                        session_id,
                        &db_core::QueryRequest {
                            sql,
                            confirmed_dangerous: false,
                            max_rows: None,
                        },
                    )
                    .await
                    .map(|outcome| match outcome.results.first() {
                        Some(db_core::StatementResult::Command { rows_affected, .. }) => {
                            rows_affected.unwrap_or(0)
                        }
                        _ => 0,
                    });
                    EditFetch {
                        tab_id: tab,
                        key,
                        value,
                        result,
                    }
                },
            );
        }
    }

    pub fn data_toggle_boolean(&mut self, tab_id: &str, row: usize, col: usize) {
        let Some(state) = self.data_tabs.get(tab_id) else {
            return;
        };
        if !state.can_edit_boolean(row, col) {
            return;
        }
        // Writes need a read-write session.
        let session = self
            .conn
            .active()
            .filter(|session| session.session_id == state.session_id)
            .cloned();
        let Some(session) = session else {
            return;
        };
        if session.access_mode != db_core::AccessMode::ReadWrite {
            let state = self.data_tabs.get_mut(tab_id).expect("state");
            state.cell_edit_error = Some(DisplayError {
                kind: "readOnlyViolation".into(),
                message: t!("grid.error.read_only").into(),
                code: None,
                detail: None,
                hint: Some(t!("grid.error.read_only_help").into()),
                position: None,
            });
            return;
        }
        let state = self.data_tabs.get(tab_id).expect("state");
        let key = cell_key(row, col);
        if state.pending_cells.contains(&key) {
            return;
        }
        let current = state
            .current_cell_text(row, col)
            .and_then(|value| grid::boolean_cell_value(&value));
        let Some(current) = current else {
            return;
        };
        let next = !current;
        self.start_cell_edit_update(tab_id, row, col, grid::CellUpdateValue::Bool(next));
    }
}

/// Advance `column` through ascending, descending and unsorted. A newly sorted
/// column gets the lowest priority; changing its direction keeps its place.
fn cycle_sort(sort: &mut Vec<SortSpec>, column: String) {
    match sort.iter().position(|spec| spec.column == column) {
        Some(index) => match sort[index].direction {
            SortDirection::Asc => sort[index].direction = SortDirection::Desc,
            SortDirection::Desc => {
                sort.remove(index);
            }
        },
        None => sort.push(SortSpec {
            column,
            direction: SortDirection::Asc,
        }),
    }
}

fn page_rows_request(state: &DataTabState, offset: u64) -> RowsRequest {
    RowsRequest {
        table: state.table.clone(),
        offset,
        limit: state.page_size,
        sort: state.sort.clone(),
        quick_filter: if state.filter_applied.is_empty() {
            None
        } else {
            Some(state.filter_applied.clone())
        },
    }
}

fn is_valid_page_size(size: u32) -> bool {
    page_size_options(DEFAULT_LIMITS.max_rows as u32).contains(&size)
}

fn apply_saved_geometry(state: &mut DataTabState, saved: Option<&TableGridPrefs>) {
    let Some(saved) = saved else {
        return;
    };
    for (index, column) in state.columns.iter().enumerate() {
        if let Some(width) = saved.widths.get(&column.name) {
            state.grid.set_column_width(column_id(index), *width);
        }
    }
    if !saved.order.is_empty() && !state.columns.is_empty() {
        let mut order = Vec::with_capacity(saved.order.len() + 1);
        order.push(GUTTER_COLUMN_ID.to_string());
        for name in &saved.order {
            if let Some(index) = state.columns.iter().position(|column| &column.name == name) {
                order.push(column_id(index));
            }
        }
        state.grid.set_column_order(order);
    }
}

pub fn column_id(index: usize) -> String {
    format!("c{index}")
}

pub fn column_index_from_id(id: &str) -> Option<usize> {
    id.strip_prefix('c')?.parse::<usize>().ok()
}

/// Initial/resolved column width in points for a data column.
pub fn column_width(meta: &GridColumn, state: &TableState, index: usize) -> f32 {
    state
        .column_width(&column_id(index))
        .unwrap_or_else(|| grid::compute_initial_column_width(meta))
        .clamp(grid::GRID_MIN_COLUMN_WIDTH, grid::GRID_MAX_COLUMN_WIDTH)
}

// ---------------------------------------------------------------------------
// Deterministic demo fixtures for scenes and headless tests
// ---------------------------------------------------------------------------

fn demo_total_rows(table: &TableRef) -> usize {
    match table.name.as_str() {
        "orders" => 48_210,
        "users" => 12_840,
        "order_items" => 182_340,
        "product_catalog" => 2_600,
        "audit_log" => 9_000,
        "active_orders" => 1_200,
        "monthly_revenue" => 24,
        _ => 1_000,
    }
}

const DEMO_COLUMNS: [(&str, &str); 10] = [
    ("id", "bigint"),
    ("customer_id", "bigint"),
    ("customer", "text"),
    ("status", "text"),
    ("metadata", "jsonb"),
    ("total", "numeric(12,2)"),
    ("is_paid", "boolean"),
    ("created_at", "timestamp with time zone"),
    ("notes", "text"),
    ("due_date", "date"),
];

const DEMO_NAMES: [&str; 8] = [
    "Ada Lovelace",
    "Grace Hopper",
    "Alan Turing",
    "Katherine Johnson",
    "Linus Torvalds",
    "Margaret Hamilton",
    "Barbara Liskov",
    "Donald Knuth",
];
const DEMO_STATUSES: [&str; 5] = ["paid", "pending", "shipped", "refunded", "cancelled"];
const DEMO_SOURCES: [&str; 4] = ["web", "mobile", "api", "partner"];

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn demo_row_values(index: usize) -> Vec<Option<String>> {
    let r = splitmix(index as u64 ^ 0x4f52_4445_5253);
    let id = (index + 1).to_string();
    let customer_id = ((r % 5_000) + 1).to_string();
    let customer = DEMO_NAMES[(r % 8) as usize];
    let status = if index.is_multiple_of(13) {
        None
    } else {
        Some(DEMO_STATUSES[((r >> 8) % 5) as usize].to_string())
    };
    let total = if index.is_multiple_of(19) {
        None
    } else {
        let cents = (r >> 12) % 250_000;
        Some(format!("{}.{:02}", cents / 100, cents % 100))
    };
    let is_paid = if index.is_multiple_of(29) {
        None
    } else {
        Some(
            if !(r >> 17).is_multiple_of(3) {
                "true"
            } else {
                "false"
            }
            .to_string(),
        )
    };
    let metadata = if index.is_multiple_of(17) {
        None
    } else {
        let source = DEMO_SOURCES[((r >> 19) % 4) as usize];
        let attempts = (r >> 23) % 4;
        let flag_count = ((r >> 27) % 4) + 1;
        let flags: Vec<String> = (0..flag_count)
            .map(|i| format!("\"f{}\"", ((r >> (29 + i * 3)) % 9) + 1))
            .collect();
        Some(format!(
            "{{\"source\":\"{source}\",\"attempts\":{attempts},\"flags\":[{}]}}",
            flags.join(",")
        ))
    };
    let (month, day) = if index.is_multiple_of(3) {
        (11, 28)
    } else {
        (12, (index % 19) + 1)
    };
    let hour = (r >> 33) % 24;
    let minute = (r >> 41) % 60;
    let second = (r >> 49) % 60;
    let created_at = Some(format!(
        "2026-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}+00"
    ));
    let notes = if index.is_multiple_of(3) {
        None
    } else if index.is_multiple_of(5) {
        Some(
            "Customer requested delivery after 17:00.\nCall on arrival.\tGate code 4821. Check the loading dock schedule before dispatching; the previous courier reported a locked service entrance and had to wait for the building manager."
                .to_string(),
        )
    } else {
        Some(format!("Standard delivery note #{}", (r >> 15) % 1000))
    };
    let due_date = if index.is_multiple_of(11) {
        None
    } else {
        Some(format!("2026-{month:02}-{day:02}"))
    };
    vec![
        Some(id),
        Some(customer_id),
        Some(customer.to_string()),
        status,
        metadata,
        total,
        is_paid,
        created_at,
        notes,
        due_date,
    ]
}

fn demo_result_columns(table: &TableRef) -> Vec<ResultColumn> {
    let _ = table;
    DEMO_COLUMNS
        .iter()
        .map(|(name, type_name)| ResultColumn {
            name: (*name).to_string(),
            type_name: Some((*type_name).to_string()),
        })
        .collect()
}

/// Deterministic synthetic server page for demo scenes and headless tests.
pub fn demo_rows_page(req: &RowsRequest) -> RowsPage {
    let total = demo_total_rows(&req.table);
    let start = (req.offset as usize).min(total);
    let limit = req.limit as usize;
    let end = start.saturating_add(limit).min(total);
    let columns = demo_result_columns(&req.table);
    let mut rows: Vec<Vec<Option<String>>> = (start..end).map(demo_row_values).collect();
    if let Some(filter) = req
        .quick_filter
        .as_deref()
        .map(str::trim)
        .filter(|filter| !filter.is_empty())
    {
        let needle = filter.to_lowercase();
        rows.retain(|row| {
            row.iter().any(|cell| {
                cell.as_deref()
                    .is_some_and(|value| value.to_lowercase().contains(&needle))
            })
        });
    }
    // Stable sorts from the lowest to the highest priority column.
    for sort in req.sort.iter().rev() {
        let Some(col_index) = columns.iter().position(|c| c.name == sort.column) else {
            continue;
        };
        rows.sort_by(|a, b| {
            let left = a.get(col_index).and_then(|v| v.as_deref());
            let right = b.get(col_index).and_then(|v| v.as_deref());
            let order = match (left, right) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(l), Some(r)) => match (l.parse::<f64>(), r.parse::<f64>()) {
                    (Ok(ln), Ok(rn)) => ln.total_cmp(&rn),
                    _ => l.to_lowercase().cmp(&r.to_lowercase()),
                },
            };
            match sort.direction {
                SortDirection::Asc => order,
                SortDirection::Desc => order.reverse(),
            }
        });
    }
    let returned = rows.len() as u64;
    let has_more = (start + limit) < total;
    RowsPage {
        result: db_core::ResultSet {
            columns,
            rows,
            truncated_cells: Vec::new(),
            row_count: returned,
            has_more,
        },
        offset: req.offset,
        limit: req.limit,
        elapsed_ms: 0.6,
    }
}

/// Deterministic synthetic table schema for demo scenes and headless tests.
pub fn demo_table_schema(table: &TableRef) -> TableSchema {
    let ordinal_columns: Vec<ColumnInfo> = DEMO_COLUMNS
        .iter()
        .enumerate()
        .map(|(index, (name, data_type))| ColumnInfo {
            ordinal: index as i32 + 1,
            name: (*name).to_string(),
            data_type: (*data_type).to_string(),
            nullable: !matches!(*name, "id" | "customer_id" | "customer"),
            default: match *name {
                "status" => Some("'pending'::text".into()),
                "is_paid" => Some("false".into()),
                "created_at" => Some("now()".into()),
                _ => None,
            },
            is_primary_key: *name == "id",
            identity: if *name == "id" {
                Some("BY DEFAULT".into())
            } else {
                None
            },
            generated: None,
            comment: match *name {
                "id" => Some("Order primary key".into()),
                "customer_id" => Some("References the customer record".into()),
                "metadata" => Some("Raw checkout payload from the storefront".into()),
                _ => None,
            },
        })
        .collect();
    let estimated_rows = Some(demo_total_rows(table) as i64);
    let comment = if table.name == "orders" {
        Some("Customer orders placed through the web, mobile API and partner integrations.".into())
    } else {
        None
    };
    TableSchema {
        table: TableInfo {
            schema: table.schema.clone(),
            name: table.name.clone(),
            kind: TableKind::Table,
            estimated_rows,
            size_bytes: Some(1_572_864),
            comment,
        },
        columns: ordinal_columns,
        primary_key: vec!["id".into()],
        indexes: vec![
            IndexInfo {
                name: "orders_pkey".into(),
                columns: vec!["id".into()],
                is_unique: true,
                is_primary: true,
                method: "btree".into(),
                definition: "CREATE UNIQUE INDEX orders_pkey ON public.orders USING btree (id)".into(),
            },
            IndexInfo {
                name: "orders_customer_id_idx".into(),
                columns: vec!["customer_id".into()],
                is_unique: false,
                is_primary: false,
                method: "btree".into(),
                definition: "CREATE INDEX orders_customer_id_idx ON public.orders USING btree (customer_id)".into(),
            },
            IndexInfo {
                name: "orders_created_at_idx".into(),
                columns: vec!["created_at".into()],
                is_unique: false,
                is_primary: false,
                method: "btree".into(),
                definition: "CREATE INDEX orders_created_at_idx ON public.orders USING btree (created_at DESC)".into(),
            },
        ],
        foreign_keys: vec![ForeignKeyInfo {
            name: "orders_customer_id_fkey".into(),
            columns: vec!["customer_id".into()],
            referenced_schema: "public".into(),
            referenced_table: "customers".into(),
            referenced_columns: vec!["id".into()],
            on_update: "NO ACTION".into(),
            on_delete: "CASCADE".into(),
        }],
    }
}

/// Build a seeded DataTabState for demo scenes/tests (preloaded, no network).
pub fn seeded_data_tab(
    tab_id: String,
    session_id: Uuid,
    table: TableRef,
    req: &RowsRequest,
) -> DataTabState {
    let mut state = DataTabState::new(tab_id, session_id, table.clone(), true, None);
    let schema = demo_table_schema(&table);
    let prepared = PreparedPage::from_rows_page(demo_rows_page(req));
    let page = GridPage::from_prepared(prepared, Some(&schema));
    state.columns = page.columns.clone();
    state.page = Some(page);
    state.loading = false;
    state.page_size = req.limit;
    state.offset = req.offset;
    state.sort = req.sort.clone();
    state.filter_applied = req.quick_filter.clone().unwrap_or_default();
    state.filter.replace_text(&state.filter_applied);
    state.schema_info = Some(schema);
    state.schema_loaded = true;
    state.columns_applied = true;
    state
}

/// Build a seeded StructureTabState for demo scenes/tests (preloaded).
pub fn seeded_structure_tab(
    tab_id: String,
    session_id: Uuid,
    table: TableRef,
) -> StructureTabState {
    let mut state = StructureTabState::new(tab_id, session_id, table.clone(), true, None);
    state.schema = Some(demo_table_schema(&table));
    state.loading = false;
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_parser_keeps_offset_and_accepts_fractions() {
        let parsed = parse_timestamp_text("2026-12-20 13:45:59.123456+05:30").unwrap();
        assert_eq!(parsed.suffix, "+05:30");
        assert_eq!(parsed.serialize(), "2026-12-20 13:45:59+05:30");
        let parsed = parse_timestamp_text("2026-12-20T13:45+01").unwrap();
        assert_eq!(parsed.suffix, "+01");
        assert_eq!(parsed.serialize(), "2026-12-20 13:45:00+01");
        let parsed = parse_timestamp_text("2026-12-20 13:45:59").unwrap();
        assert_eq!(parsed.suffix, "");
        assert_eq!(parsed.serialize(), "2026-12-20 13:45:59");
        let parsed = parse_timestamp_text("2026-12-20 00:00:00-05:30").unwrap();
        assert_eq!(parsed.suffix, "-05:30");
        assert_eq!(parsed.serialize(), "2026-12-20 00:00:00-05:30");
        for bad in [
            "infinity",
            "-infinity",
            "0001-01-01 00:00:00 BC",
            "2026-12-20",
            "2026-12-20 25:00:00",
            "2026-12-20 12:00:00+",
            "2026-12-20 12:00:00.12x+00",
            "2026-02-30 12:00:00",
        ] {
            assert!(parse_timestamp_text(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn editor_builders_fall_back_to_text_for_unparseable_dates() {
        let date = build_cell_editor(0, 0, "date", Some("2026-12-20".into()));
        assert!(matches!(date.kind, CellEditorKind::Date(_)));
        let fallback = build_cell_editor(0, 0, "date", Some("infinity".into()));
        assert!(matches!(fallback.kind, CellEditorKind::Text(_)));
        let timestamp = build_cell_editor(
            0,
            0,
            "timestamp with time zone",
            Some("2026-12-20 13:45:59.5+00".into()),
        );
        match timestamp.kind {
            CellEditorKind::DateTime(_, suffix) => assert_eq!(suffix.as_deref(), Some("+00")),
            _ => panic!("datetime editor"),
        }
        let timestamp_fallback = build_cell_editor(0, 0, "timestamp", Some("infinity".into()));
        assert!(matches!(timestamp_fallback.kind, CellEditorKind::Text(_)));
        let text = build_cell_editor(0, 0, "text", Some("hello".into()));
        match text.kind {
            CellEditorKind::Text(edit) => {
                assert_eq!(edit.text, "hello");
                assert_eq!(edit.range(), (0, 5));
                assert!(edit.focused);
            }
            _ => panic!("text editor"),
        }
    }

    #[test]
    fn datetime_update_ignores_unchanged_fraction_and_appends_suffix() {
        let original = "2026-12-20 13:45:59.123456+00";
        let value = DateTimeValue::new(
            DateValue::new(2026, 12, 20).unwrap(),
            TimeValue::new(13, 45, 59).unwrap(),
        );
        let state = DateTimeFieldState::new(Some(value));
        assert_eq!(
            datetime_editor_update(&state, Some("+00"), Some(original), false),
            None
        );
        assert_eq!(
            datetime_editor_update(&state, Some("+00"), Some(original), true),
            None
        );
        let changed = DateTimeFieldState::new(Some(DateTimeValue::new(
            DateValue::new(2026, 12, 21).unwrap(),
            TimeValue::new(13, 45, 59).unwrap(),
        )));
        assert_eq!(
            datetime_editor_update(&changed, Some("+00"), Some(original), true),
            Some(grid::CellUpdateValue::Text("2026-12-21 13:45:59+00".into()))
        );
        let cleared = DateTimeFieldState::empty();
        assert_eq!(
            datetime_editor_update(&cleared, Some("+00"), Some(original), true),
            Some(grid::CellUpdateValue::Null)
        );
        assert_eq!(
            datetime_editor_update(&cleared, None, None, true),
            None,
            "NULL left empty stays unchanged"
        );
    }

    #[test]
    fn grid_page_append_extends_cells_ids_truncation_and_counts() {
        let columns = vec![
            ResultColumn {
                name: "id".into(),
                type_name: Some("bigint".into()),
            },
            ResultColumn {
                name: "name".into(),
                type_name: Some("text".into()),
            },
        ];
        let make_page = |offset: u64,
                         rows: Vec<Vec<Option<String>>>,
                         has_more: bool,
                         truncated: Vec<[u32; 2]>| {
            let row_count = rows.len() as u64;
            let page = RowsPage {
                result: db_core::ResultSet {
                    columns: columns.clone(),
                    rows,
                    truncated_cells: truncated,
                    row_count,
                    has_more,
                },
                offset,
                limit: 2,
                elapsed_ms: if offset == 0 { 1.0 } else { 2.5 },
            };
            PreparedPage::from_rows_page(page)
        };
        let mut page = GridPage::from_prepared(
            make_page(
                0,
                vec![
                    vec![Some("1".into()), Some("a".into())],
                    vec![Some("2".into()), Some("b".into())],
                ],
                true,
                vec![[1, 1]],
            ),
            None,
        );
        assert_eq!(page.page_rows(), 2);
        assert_eq!(page.row_count, 2);
        let first_row_id = page.row_id(0).to_string();
        let second_row_id = page.row_id(1).to_string();

        assert!(page.append(make_page(
            2,
            vec![
                vec![Some("3".into()), Some("c".into())],
                vec![Some("4".into()), None],
            ],
            false,
            vec![[0, 0]],
        )));
        assert_eq!(page.page_rows(), 4);
        assert_eq!(page.row_count, 4);
        assert_eq!(page.offset, 0);
        assert!(!page.has_more);
        assert_eq!(page.elapsed_ms, 2.5);
        assert_eq!(page.raw(0, 0), Some("1"));
        assert_eq!(page.raw(2, 0), Some("3"));
        assert_eq!(page.raw(2, 1), Some("c"));
        assert_eq!(page.raw(3, 0), Some("4"));
        assert_eq!(page.raw(3, 1), None);
        assert_eq!(page.row_id(0), first_row_id);
        assert_eq!(page.row_id(1), second_row_id);
        assert_eq!(page.row_ids.len(), 4 * ROW_ID_LEN);
        assert_eq!(page.row_id(2), "00000002");
        assert_eq!(page.row_id(3), "00000003");
        assert!(page.is_truncated(1, 1), "existing truncation kept");
        assert!(
            page.is_truncated(2, 0),
            "incoming truncation shifted by page rows"
        );
        assert!(!page.is_truncated(0, 0));

        // A page that does not continue this window's offset is discarded.
        let stale = make_page(
            2,
            vec![vec![Some("9".into()), Some("z".into())]],
            false,
            vec![],
        );
        assert!(!page.append(stale));
        assert_eq!(page.page_rows(), 4);
        assert_eq!(page.row_count, 4);
        assert_eq!(page.raw(2, 0), Some("3"));
    }

    fn seeded_orders_tab() -> (AppState, String) {
        let s = crate::test_support::demo_data_state();
        let tab_id = s.data_tabs.keys().next().cloned().expect("seeded tab");
        (s, tab_id)
    }

    #[test]
    fn editor_sql_uses_applied_filter_only() {
        let (mut s, tab_id) = seeded_orders_tab();
        let state = s.data_tabs.get_mut(&tab_id).expect("tab state");
        state.filter.replace_text("typed-only");
        let sql = state.editor_sql(SqlDialect::Postgres).expect("sql");
        assert!(!sql.contains("typed-only"), "{sql}");

        state.filter_applied = "applied-term".into();
        let sql = state.editor_sql(SqlDialect::Postgres).expect("sql");
        assert!(sql.contains("applied-term"), "{sql}");
        assert!(!sql.contains("typed-only"), "{sql}");
    }

    #[test]
    fn editor_sql_limit_covers_appended_rows() {
        let (mut s, tab_id) = seeded_orders_tab();
        let state = s.data_tabs.get_mut(&tab_id).expect("tab state");
        let mut request = page_rows_request(state, 0);
        request.limit = 500;
        let first = PreparedPage::from_rows_page(demo_rows_page(&request));
        state.page = Some(GridPage::from_prepared(first, state.schema_info.as_ref()));
        state.page_size = 500;
        state.offset = 0;
        state.loading = false;
        request.offset = 500;
        let next = PreparedPage::from_rows_page(demo_rows_page(&request));
        assert!(state.page.as_mut().expect("page").append(next));

        let sql = state.editor_sql(SqlDialect::Postgres).expect("sql");
        assert!(sql.ends_with("\nLIMIT 1000;"), "{sql}");
        assert!(!sql.contains("OFFSET"), "{sql}");

        // A reload in flight describes the new fetch, not the loaded page.
        state.loading = true;
        state.offset = 1500;
        let sql = state.editor_sql(SqlDialect::Postgres).expect("sql");
        assert!(sql.ends_with("\nLIMIT 500 OFFSET 1500;"), "{sql}");
    }

    #[test]
    fn data_open_query_opens_a_new_tab_in_the_session_dialect() {
        let (mut s, tab_id) = seeded_orders_tab();
        let session_id = s.data_tabs[&tab_id].session_id;
        for session in &mut s.conn.sessions {
            if session.session_id == session_id {
                session.kind = db_core::DbKind::MySql;
                session.server_info.kind = db_core::DbKind::MySql;
            }
        }
        let before = s.tabs.tabs(session_id).len();

        assert!(s.data_open_query(&tab_id));
        assert!(s.data_open_query(&tab_id));
        assert_eq!(s.tabs.tabs(session_id).len(), before + 2);
        let tab = s.tabs.active_tab(session_id).expect("active tab");
        assert_eq!(tab.kind, TabKind::Sql);
        let sql = tab.sql.as_deref().expect("sql");
        assert!(sql.contains('`'), "{sql}");

        s.data_tabs
            .get_mut(&tab_id)
            .expect("tab state")
            .schema_loaded = false;
        assert!(!s.data_open_query(&tab_id));
        assert!(!s.data_open_query("missing"));
        assert_eq!(s.tabs.tabs(session_id).len(), before + 2);
    }

    #[test]
    fn data_load_more_is_noop_when_disabled_or_exhausted() {
        let (mut s, tab_id) = seeded_orders_tab();
        s.data_set_auto_paginate(false);
        s.data_load_more(&tab_id);
        let state = &s.data_tabs[&tab_id];
        assert!(!state.loading_more);
        assert!(!state.loading);

        s.data_set_auto_paginate(true);
        s.data_tabs
            .get_mut(&tab_id)
            .and_then(|state| state.page.as_mut())
            .expect("page")
            .has_more = false;
        s.data_load_more(&tab_id);
        let state = &s.data_tabs[&tab_id];
        assert!(!state.loading_more);
        assert!(!state.loading);
    }

    #[test]
    fn apply_append_fetch_preserves_page_extras_and_discards_stale() {
        let (mut s, tab_id) = seeded_orders_tab();
        {
            let state = s.data_tabs.get_mut(&tab_id).expect("tab state");
            state.selection = Some(GridCoordinate::new(3, 2));
            state.inspect = Some(GridCoordinate::new(3, 2));
            state
                .cell_overrides
                .insert(cell_key(3, 2), Some("edited".into()));
            state.pending_cells.insert(cell_key(4, 2));
            state.editing = Some(build_cell_editor(3, 2, "text", Some("x".into())));
            state.loading_more = true;
        }
        let table = s.data_tabs[&tab_id].table.clone();
        let prepared = PreparedPage::from_rows_page(demo_rows_page(&RowsRequest {
            table: table.clone(),
            offset: 500,
            limit: 500,
            sort: Vec::new(),
            quick_filter: None,
        }));
        assert!(
            !s.apply_page_fetch(&tab_id, true, Ok(prepared)),
            "append does not request scroll-to-top"
        );
        {
            let state = &s.data_tabs[&tab_id];
            assert!(!state.loading_more);
            assert!(!state.loading);
            assert_eq!(state.page.as_ref().unwrap().page_rows(), 1000);
            assert_eq!(state.range_label(), "rows 1–1,000+");
            assert_eq!(state.offset, 0);
            assert_eq!(state.selection, Some(GridCoordinate::new(3, 2)));
            assert_eq!(state.inspect, Some(GridCoordinate::new(3, 2)));
            assert_eq!(
                state.cell_overrides.get(&cell_key(3, 2)),
                Some(&Some("edited".to_string()))
            );
            assert!(state.pending_cells.contains(&cell_key(4, 2)));
            assert!(state.editing.is_some(), "open editor preserved");
            assert!(state.error.is_none());
        }

        // Duplicate/stale append for the already-loaded offset is discarded.
        let stale = PreparedPage::from_rows_page(demo_rows_page(&RowsRequest {
            table: table.clone(),
            offset: 500,
            limit: 500,
            sort: Vec::new(),
            quick_filter: None,
        }));
        assert!(!s.apply_page_fetch(&tab_id, true, Ok(stale)));
        assert_eq!(
            s.data_tabs[&tab_id].page.as_ref().unwrap().page_rows(),
            1000
        );

        // An append error keeps the loaded page and shows the error row.
        assert!(!s.apply_page_fetch(&tab_id, true, Err(CommandError::SessionNotFound)));
        let state = &s.data_tabs[&tab_id];
        assert!(!state.loading_more);
        assert_eq!(state.page.as_ref().unwrap().page_rows(), 1000);
        assert!(state.error.is_some());
    }

    #[test]
    fn date_update_serializes_iso_and_detects_unchanged() {
        let state = DateFieldState::new(Some(DateValue::new(2026, 12, 20).unwrap()));
        assert_eq!(date_editor_update(&state, Some("2026-12-20"), false), None);
        assert_eq!(date_editor_update(&state, Some("2026-12-20"), true), None);
        assert_eq!(
            date_editor_update(&state, Some("2026-12-19"), true),
            Some(grid::CellUpdateValue::Text("2026-12-20".into()))
        );
        assert_eq!(
            date_editor_update(&state, None, true),
            Some(grid::CellUpdateValue::Text("2026-12-20".into()))
        );
        let empty = DateFieldState::empty();
        assert_eq!(
            date_editor_update(&empty, Some("2026-12-20"), true),
            Some(grid::CellUpdateValue::Null)
        );
        assert_eq!(date_editor_update(&empty, None, true), None);
    }
}
