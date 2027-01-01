//! Shared result-grid model and actions used by the Data tab and SQL results.
//!
//! The phase-4 grid (virtualized rune-kit `Table`, `PreparedPage`/`GridPage`
//! cell cache, inspector, copy and keyboard navigation) is factored behind
//! [`GridOwner`] so both the table browser and SQL statement results render and
//! behave identically without duplicating the view.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use db_core::{ColumnSource, SortTermInfo};
use rune::{Key, KeyEvent, PointerPress, Tx, WakeKey};
use rune_kit::TableState;

use crate::data::{
    ACTIVE_CELL_KEY, DataTabState, GridPage, INSPECTOR_DEFAULT_WIDTH, PreparedPage, column_id,
};
use crate::grid::{
    GridColumn, GridCoordinate, GridForeignKey, GridNavKey, GridNavOptions, ReferencedRowValue,
    build_referenced_row_sql, move_grid_selection,
};
use crate::manager::DisplayError;
use crate::sql_tab::ResultKeys;
use crate::state::AppState;

static NEXT_RESULT_WAKE: AtomicU64 = AtomicU64::new(1);

/// Stand-alone grid state for SQL statement results (read-only).
pub struct ResultGridState {
    pub grid: TableState,
    pub grid_key: String,
    pub columns: Vec<GridColumn>,
    /// Source table column of each result column, aligned with `columns`.
    pub sources: Vec<Option<ColumnSource>>,
    pub page: Option<GridPage>,
    pub selection: Option<GridCoordinate>,
    pub inspect: Option<GridCoordinate>,
    pub inspector_width: f32,
    pub inspector_drag_start: Option<f32>,
    pub copied_until: Option<f64>,
    pub copied_wake: WakeKey,
    pub last_copied: Option<String>,
    pub inspector_copied: bool,
    pub grid_height: f32,
    pub columns_applied: bool,
    /// Bumped whenever `columns` metadata changes after the result was shown.
    pub version: u64,
    /// Columns forming the full primary key of the only source table, else empty.
    pub unique_key: Vec<usize>,
    /// The statement's `ORDER BY`; `None` is a result that cannot be sorted.
    pub sort: Option<Vec<SortTermInfo>>,
}

impl ResultGridState {
    pub fn new(grid_key: String) -> Self {
        Self {
            grid: TableState::new().key(grid_key.clone()),
            grid_key,
            columns: Vec::new(),
            sources: Vec::new(),
            page: None,
            selection: None,
            inspect: None,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
            inspector_drag_start: None,
            copied_until: None,
            copied_wake: WakeKey::new(NEXT_RESULT_WAKE.fetch_add(1, Ordering::Relaxed)),
            last_copied: None,
            inspector_copied: false,
            grid_height: 320.0,
            columns_applied: false,
            version: 0,
            unique_key: Vec::new(),
            sort: None,
        }
    }

    pub fn from_prepared(prepared: PreparedPage, grid_key: String) -> Self {
        let page = GridPage::from_prepared(prepared, None);
        let columns = page.columns.clone();
        Self {
            grid: TableState::new().key(grid_key.clone()),
            grid_key,
            columns,
            sources: Vec::new(),
            page: Some(page),
            selection: None,
            inspect: None,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
            inspector_drag_start: None,
            copied_until: None,
            copied_wake: WakeKey::new(NEXT_RESULT_WAKE.fetch_add(1, Ordering::Relaxed)),
            last_copied: None,
            inspector_copied: false,
            grid_height: 320.0,
            columns_applied: true,
            version: 0,
            unique_key: Vec::new(),
            sort: None,
        }
    }

    /// Add PK/FK flags, missing type names and column sources to the columns.
    /// Cell alignment (`page.numeric`) stays as detected from the result itself.
    pub fn apply_keys(&mut self, keys: ResultKeys) {
        if keys.columns.len() != self.columns.len() {
            return;
        }
        for (column, key) in self.columns.iter_mut().zip(keys.columns) {
            if let Some((meta, data_type)) = key {
                column.is_primary_key = meta.is_primary_key;
                column.foreign_key = meta.foreign_key;
                column.type_name.get_or_insert(data_type);
            }
        }
        self.sources = if keys.sources.len() == self.columns.len() {
            keys.sources
        } else {
            vec![None; self.columns.len()]
        };
        self.unique_key = keys.unique_key;
        self.version = self.version.wrapping_add(1);
    }

    /// Replace the rows by a re-run with the same columns. Column layout, key
    /// metadata and sources stay aligned.
    pub fn replace_page(&mut self, prepared: PreparedPage) {
        self.page = Some(GridPage::from_prepared(prepared, None));
        self.selection = None;
        self.inspect = None;
        self.inspector_copied = false;
        self.version = self.version.wrapping_add(1);
    }

    pub fn row_count(&self) -> usize {
        self.page.as_ref().map_or(0, GridPage::page_rows)
    }

    pub fn current_cell_text(&self, row: usize, col: usize) -> Option<String> {
        self.page.as_ref()?.raw(row, col).map(str::to_string)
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
}

/// Values for the row a foreign key points at, resolved from the clicked Data
/// tab cell and its partner columns by local column name. Missing, ambiguous,
/// NULL or server-truncated values make the query unavailable.
fn data_referenced_row_values(
    state: &DataTabState,
    row: usize,
    col: usize,
    fk: &GridForeignKey,
) -> Option<Vec<ReferencedRowValue>> {
    let page = state.page.as_ref()?;
    let clicked = state.columns.get(col)?;
    if row >= page.page_rows() || col >= state.columns.len() {
        return None;
    }
    let clicked_local = clicked.name.as_str();
    if !fk.pairs.iter().any(|(local, _)| local == clicked_local) {
        return None;
    }
    let mut values = Vec::with_capacity(fk.pairs.len());
    for (local, _) in &fk.pairs {
        if local == clicked_local {
            if page.is_truncated(row, col) {
                return None;
            }
            values.push(ReferencedRowValue {
                value: Some(state.current_cell_text(row, col)?),
                type_name: clicked.type_name.clone(),
            });
            continue;
        }
        let mut matches = state
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.name == local.as_str());
        let (index, partner) = matches.next()?;
        if matches.next().is_some() || page.is_truncated(row, index) {
            return None;
        }
        values.push(ReferencedRowValue {
            value: Some(state.current_cell_text(row, index)?),
            type_name: partner.type_name.clone(),
        });
    }
    Some(values)
}

/// Values for the row a foreign key points at, resolved from the clicked SQL
/// result cell and its partner columns by source column in the same source
/// table. Missing, ambiguous, NULL or server-truncated values make the query
/// unavailable.
fn result_referenced_row_values(
    state: &ResultGridState,
    row: usize,
    col: usize,
    fk: &GridForeignKey,
) -> Option<Vec<ReferencedRowValue>> {
    let page = state.page.as_ref()?;
    let clicked = state.columns.get(col)?;
    if row >= page.page_rows() || col >= state.columns.len() {
        return None;
    }
    let clicked_source = state.sources.get(col)?.as_ref()?;
    let clicked_local = clicked_source.column.as_str();
    if !fk.pairs.iter().any(|(local, _)| local == clicked_local) {
        return None;
    }
    let mut values = Vec::with_capacity(fk.pairs.len());
    for (local, _) in &fk.pairs {
        if local == clicked_local {
            if page.is_truncated(row, col) {
                return None;
            }
            values.push(ReferencedRowValue {
                value: Some(state.current_cell_text(row, col)?),
                type_name: clicked.type_name.clone(),
            });
            continue;
        }
        let mut matches = state
            .sources
            .iter()
            .enumerate()
            .filter_map(|(index, source)| {
                let source = source.as_ref()?;
                (source.table == clicked_source.table && source.column == local.as_str())
                    .then_some(index)
            });
        let index = matches.next()?;
        if matches.next().is_some() || page.is_truncated(row, index) {
            return None;
        }
        let partner = state.columns.get(index)?;
        values.push(ReferencedRowValue {
            value: Some(state.current_cell_text(row, index)?),
            type_name: partner.type_name.clone(),
        });
    }
    Some(values)
}

/// Which view owns a rendered result grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GridOwner {
    Data(String),
    SqlResult { tab_id: String, result_index: usize },
}

impl GridOwner {
    pub fn key(&self) -> String {
        match self {
            GridOwner::Data(tab_id) => format!("data-{tab_id}"),
            GridOwner::SqlResult {
                tab_id,
                result_index,
            } => format!("sql-{tab_id}-{result_index}"),
        }
    }

    pub fn is_data(&self) -> bool {
        matches!(self, GridOwner::Data(_))
    }

    pub fn tab_id(&self) -> &str {
        match self {
            GridOwner::Data(tab_id) | GridOwner::SqlResult { tab_id, .. } => tab_id,
        }
    }
}

/// An open cell context menu: the grid it belongs to and where it was opened.
#[derive(Clone, Debug)]
pub struct CellMenu {
    pub owner: GridOwner,
    pub point: PointerPress,
}

#[derive(Clone, Copy)]
pub enum GridRef<'a> {
    Data(&'a DataTabState),
    Sql(&'a ResultGridState),
}

pub enum GridMut<'a> {
    Data(&'a mut DataTabState),
    Sql(&'a mut ResultGridState),
}

pub fn grid_ref<'a>(s: &'a AppState, owner: &GridOwner) -> Option<GridRef<'a>> {
    match owner {
        GridOwner::Data(tab_id) => s.data_tabs.get(tab_id).map(GridRef::Data),
        GridOwner::SqlResult {
            tab_id,
            result_index,
        } => s
            .sql_tabs
            .get(tab_id)
            .and_then(|state| state.result_grid(*result_index))
            .map(GridRef::Sql),
    }
}

pub fn grid_mut<'a>(s: &'a mut AppState, owner: &GridOwner) -> Option<GridMut<'a>> {
    match owner {
        GridOwner::Data(tab_id) => s.data_tabs.get_mut(tab_id).map(GridMut::Data),
        GridOwner::SqlResult {
            tab_id,
            result_index,
        } => s
            .sql_tabs
            .get_mut(tab_id)
            .and_then(|state| state.result_grid_mut(*result_index))
            .map(GridMut::Sql),
    }
}

impl<'a> GridRef<'a> {
    pub fn grid(&self) -> &'a TableState {
        match self {
            GridRef::Data(state) => &state.grid,
            GridRef::Sql(state) => &state.grid,
        }
    }

    pub fn grid_key(&self) -> &'a str {
        match self {
            GridRef::Data(state) => &state.grid_key,
            GridRef::Sql(state) => &state.grid_key,
        }
    }

    pub fn columns(&self) -> &'a [GridColumn] {
        match self {
            GridRef::Data(state) => &state.columns,
            GridRef::Sql(state) => &state.columns,
        }
    }

    pub fn page(&self) -> Option<&'a GridPage> {
        match self {
            GridRef::Data(state) => state.page.as_ref(),
            GridRef::Sql(state) => state.page.as_ref(),
        }
    }

    pub fn selection(&self) -> Option<GridCoordinate> {
        match self {
            GridRef::Data(state) => state.selection,
            GridRef::Sql(state) => state.selection,
        }
    }

    pub fn inspect(&self) -> Option<GridCoordinate> {
        match self {
            GridRef::Data(state) => state.inspect,
            GridRef::Sql(state) => state.inspect,
        }
    }

    pub fn inspector_width(&self) -> f32 {
        match self {
            GridRef::Data(state) => state.inspector_width,
            GridRef::Sql(state) => state.inspector_width,
        }
    }

    pub fn inspector_drag_start(&self) -> Option<f32> {
        match self {
            GridRef::Data(state) => state.inspector_drag_start,
            GridRef::Sql(state) => state.inspector_drag_start,
        }
    }

    pub fn copied_until(&self) -> Option<f64> {
        match self {
            GridRef::Data(state) => state.copied_until,
            GridRef::Sql(state) => state.copied_until,
        }
    }

    pub fn last_copied(&self) -> Option<&'a str> {
        match self {
            GridRef::Data(state) => state.last_copied.as_deref(),
            GridRef::Sql(state) => state.last_copied.as_deref(),
        }
    }

    pub fn inspector_copied(&self) -> bool {
        match self {
            GridRef::Data(state) => state.inspector_copied,
            GridRef::Sql(state) => state.inspector_copied,
        }
    }

    pub fn grid_height(&self) -> f32 {
        match self {
            GridRef::Data(state) => state.grid_height,
            GridRef::Sql(state) => state.grid_height,
        }
    }

    pub fn page_offset(&self) -> u64 {
        self.page().map_or(0, |page| page.offset)
    }

    pub fn can_edit_boolean(&self, row: usize, col: usize) -> bool {
        match self {
            GridRef::Data(state) => state.can_edit_boolean(row, col),
            GridRef::Sql(_) => false,
        }
    }

    pub fn can_edit_cell(&self, row: usize, col: usize) -> bool {
        match self {
            GridRef::Data(state) => state.can_edit_cell(row, col),
            GridRef::Sql(_) => false,
        }
    }

    pub fn override_value(&self, key: u64) -> Option<&'a Option<String>> {
        match self {
            GridRef::Data(state) => state.cell_overrides.get(&key),
            GridRef::Sql(_) => None,
        }
    }

    pub fn pending(&self, key: u64) -> bool {
        match self {
            GridRef::Data(state) => state.pending_cells.contains(&key),
            GridRef::Sql(_) => false,
        }
    }

    pub fn current_cell_text(&self, row: usize, col: usize) -> Option<String> {
        match self {
            GridRef::Data(state) => state.current_cell_text(row, col),
            GridRef::Sql(state) => state.current_cell_text(row, col),
        }
    }

    /// The clicked cell's foreign key and the values of all its column pairs,
    /// or `None` when the cell is not a usable foreign key.
    pub fn referenced_row(
        &self,
        row: usize,
        col: usize,
    ) -> Option<(GridForeignKey, Vec<ReferencedRowValue>)> {
        match self {
            GridRef::Data(state) => {
                let fk = state.columns.get(col)?.foreign_key.clone()?;
                let values = data_referenced_row_values(state, row, col, &fk)?;
                Some((fk, values))
            }
            GridRef::Sql(state) => {
                let fk = state.columns.get(col)?.foreign_key.clone()?;
                let values = result_referenced_row_values(state, row, col, &fk)?;
                Some((fk, values))
            }
        }
    }

    pub fn inspector_value(&self) -> Option<(GridColumn, usize, Option<String>, bool)> {
        match self {
            GridRef::Data(state) => state.inspector_value(),
            GridRef::Sql(state) => state.inspector_value(),
        }
    }
}

impl<'a> GridMut<'a> {
    pub fn grid_mut(&mut self) -> &mut TableState {
        match self {
            GridMut::Data(state) => &mut state.grid,
            GridMut::Sql(state) => &mut state.grid,
        }
    }

    pub fn grid_key(&self) -> &str {
        match self {
            GridMut::Data(state) => &state.grid_key,
            GridMut::Sql(state) => &state.grid_key,
        }
    }

    pub fn columns(&self) -> &[GridColumn] {
        match self {
            GridMut::Data(state) => &state.columns,
            GridMut::Sql(state) => &state.columns,
        }
    }

    pub fn page(&self) -> Option<&GridPage> {
        match self {
            GridMut::Data(state) => state.page.as_ref(),
            GridMut::Sql(state) => state.page.as_ref(),
        }
    }

    pub fn selection(&self) -> Option<GridCoordinate> {
        match self {
            GridMut::Data(state) => state.selection,
            GridMut::Sql(state) => state.selection,
        }
    }

    pub fn set_selection(&mut self, selection: Option<GridCoordinate>) {
        match self {
            GridMut::Data(state) => state.selection = selection,
            GridMut::Sql(state) => state.selection = selection,
        }
    }

    pub fn inspect(&self) -> Option<GridCoordinate> {
        match self {
            GridMut::Data(state) => state.inspect,
            GridMut::Sql(state) => state.inspect,
        }
    }

    pub fn set_inspect(&mut self, inspect: Option<GridCoordinate>) {
        match self {
            GridMut::Data(state) => state.inspect = inspect,
            GridMut::Sql(state) => state.inspect = inspect,
        }
    }

    pub fn inspector_copied(&self) -> bool {
        match self {
            GridMut::Data(state) => state.inspector_copied,
            GridMut::Sql(state) => state.inspector_copied,
        }
    }

    pub fn set_inspector_copied(&mut self, copied: bool) {
        match self {
            GridMut::Data(state) => state.inspector_copied = copied,
            GridMut::Sql(state) => state.inspector_copied = copied,
        }
    }

    pub fn inspector_drag_start(&self) -> Option<f32> {
        match self {
            GridMut::Data(state) => state.inspector_drag_start,
            GridMut::Sql(state) => state.inspector_drag_start,
        }
    }

    pub fn set_inspector_drag_start(&mut self, start: Option<f32>) {
        match self {
            GridMut::Data(state) => state.inspector_drag_start = start,
            GridMut::Sql(state) => state.inspector_drag_start = start,
        }
    }

    pub fn inspector_width(&self) -> f32 {
        match self {
            GridMut::Data(state) => state.inspector_width,
            GridMut::Sql(state) => state.inspector_width,
        }
    }

    pub fn set_inspector_width(&mut self, width: f32) {
        match self {
            GridMut::Data(state) => state.inspector_width = width,
            GridMut::Sql(state) => state.inspector_width = width,
        }
    }

    pub fn copied_wake(&self) -> WakeKey {
        match self {
            GridMut::Data(state) => state.copied_wake,
            GridMut::Sql(state) => state.copied_wake,
        }
    }

    pub fn set_copied_until(&mut self, until: Option<f64>) {
        match self {
            GridMut::Data(state) => state.copied_until = until,
            GridMut::Sql(state) => state.copied_until = until,
        }
    }

    pub fn set_last_copied(&mut self, value: Option<String>) {
        match self {
            GridMut::Data(state) => state.last_copied = value,
            GridMut::Sql(state) => state.last_copied = value,
        }
    }

    pub fn grid_height(&self) -> f32 {
        match self {
            GridMut::Data(state) => state.grid_height,
            GridMut::Sql(state) => state.grid_height,
        }
    }

    pub fn set_grid_height(&mut self, height: f32) {
        match self {
            GridMut::Data(state) => state.grid_height = height,
            GridMut::Sql(state) => state.grid_height = height,
        }
    }

    pub fn current_cell_text(&self, row: usize, col: usize) -> Option<String> {
        match self {
            GridMut::Data(state) => state.current_cell_text(row, col),
            GridMut::Sql(state) => state.current_cell_text(row, col),
        }
    }

    pub fn inspect_or_selection(&self) -> Option<(GridCoordinate, Option<String>)> {
        let inspect = self.inspect()?;
        Some((inspect, self.current_cell_text(inspect.row, inspect.col)))
    }
}

impl AppState {
    pub fn grid_select_cell(&mut self, owner: &GridOwner, row: usize, col: usize) {
        // Selecting another cell while inline editing commits the edit first.
        if let GridOwner::Data(tab_id) = owner {
            self.data_commit_edit(tab_id);
        }
        let Some(mut grid) = grid_mut(self, owner) else {
            return;
        };
        let valid = grid
            .page()
            .is_some_and(|page| row < page.page_rows() && col < grid.columns().len());
        if !valid {
            return;
        }
        grid.set_selection(Some(GridCoordinate::new(row, col)));
    }

    /// Select the right-clicked cell and open its context menu there.
    pub fn grid_open_cell_menu(
        &mut self,
        owner: &GridOwner,
        row: usize,
        col: usize,
        point: PointerPress,
    ) {
        self.grid_select_cell(owner, row, col);
        let selected = grid_ref(self, owner).and_then(|grid| grid.selection());
        if selected == Some(GridCoordinate::new(row, col)) {
            self.cell_menu = Some(CellMenu {
                owner: owner.clone(),
                point,
            });
        }
    }

    pub fn grid_open_inspector(&mut self, owner: &GridOwner, row: usize, col: usize) {
        let Some(mut grid) = grid_mut(self, owner) else {
            return;
        };
        let valid = grid
            .page()
            .is_some_and(|page| row < page.page_rows() && col < grid.columns().len());
        if !valid {
            return;
        }
        grid.set_selection(Some(GridCoordinate::new(row, col)));
        grid.set_inspect(Some(GridCoordinate::new(row, col)));
        grid.set_inspector_copied(false);
    }

    pub fn grid_close_inspector(&mut self, owner: &GridOwner) {
        if let Some(mut grid) = grid_mut(self, owner) {
            grid.set_inspect(None);
            grid.set_inspector_copied(false);
        }
    }

    pub fn grid_copy_selected(&mut self, owner: &GridOwner, tx: &mut Tx) -> bool {
        let Some(mut grid) = grid_mut(self, owner) else {
            return false;
        };
        let Some(selection) = grid.selection() else {
            return false;
        };
        let value = grid
            .current_cell_text(selection.row, selection.col)
            .unwrap_or_default();
        tx.copy(value.clone());
        grid.set_last_copied(Some(value));
        let wake = grid.copied_wake();
        grid.set_copied_until(Some(tx.clock() + 1.2));
        tx.wake_after_key(wake, Duration::from_millis(1200));
        true
    }

    fn grid_referenced_row_target(
        &self,
        owner: &GridOwner,
    ) -> Option<(uuid::Uuid, GridForeignKey, Vec<ReferencedRowValue>)> {
        let session_id = match owner {
            GridOwner::Data(tab_id) => self.data_tabs.get(tab_id).map(|state| state.session_id)?,
            GridOwner::SqlResult { tab_id, .. } => {
                self.sql_tabs.get(tab_id).map(|state| state.session_id)?
            }
        };
        let grid = grid_ref(self, owner)?;
        let selection = grid.selection()?;
        let (fk, values) = grid.referenced_row(selection.row, selection.col)?;
        Some((session_id, fk, values))
    }

    /// Whether the selected cell can open its referenced row (foreign key
    /// column with all pair values present, untruncated and unambiguous).
    pub fn grid_can_open_referenced_row(&self, owner: &GridOwner) -> bool {
        self.grid_referenced_row_target(owner).is_some()
    }

    /// Open the selected foreign key's referenced row in a new SQL tab of the
    /// owner's session and run it immediately.
    pub fn grid_open_referenced_row(&mut self, owner: &GridOwner, tx: &mut Tx) -> bool {
        let Some((session_id, fk, values)) = self.grid_referenced_row_target(owner) else {
            return false;
        };
        let dialect = self.sql_dialect(session_id);
        let sql = match build_referenced_row_sql(&fk, &values, dialect) {
            Ok(sql) => sql,
            Err(err) => {
                if let GridOwner::Data(tab_id) = owner {
                    let message = tf!("grid.error.build_query", cause = err);
                    if let Some(state) = self.data_tabs.get_mut(tab_id) {
                        state.error = Some(DisplayError::from_message(message));
                    }
                }
                return false;
            }
        };
        let tab_id = self.tabs.new_sql_tab(session_id, Some(sql), None, true);
        self.ensure_tab_states();
        self.sql_run(&tab_id, tx)
    }

    pub fn grid_copy_inspector_value(&mut self, owner: &GridOwner, tx: &mut Tx) -> bool {
        let Some(mut grid) = grid_mut(self, owner) else {
            return false;
        };
        let Some((_inspect, value)) = grid.inspect_or_selection() else {
            return false;
        };
        let Some(value) = value else {
            return false;
        };
        tx.copy(value.clone());
        grid.set_last_copied(Some(value));
        grid.set_inspector_copied(true);
        true
    }

    pub fn grid_move_selection(
        &mut self,
        owner: &GridOwner,
        key: GridNavKey,
        ctrl_or_meta: bool,
        tx: &mut Tx,
    ) -> bool {
        let Some(mut grid) = grid_mut(self, owner) else {
            return false;
        };
        let Some(page) = grid.page() else {
            return false;
        };
        let row_count = page.page_rows();
        let col_count = grid.columns().len();
        let page_rows = ((grid.grid_height() / crate::grid::GRID_ROW_HEIGHT).floor() as usize)
            .saturating_sub(2)
            .max(1);
        let next = move_grid_selection(
            grid.selection(),
            key,
            GridNavOptions {
                row_count,
                col_count,
                page_rows,
                ctrl_or_meta,
            },
        );
        let Some(next) = next else {
            return true;
        };
        let row_id = page.row_id(next.row).to_string();
        let grid_key = grid.grid_key().to_string();
        grid.set_selection(Some(next));
        let cell_id = column_id(next.col);
        tx.scroll_into_view_in(grid_key, format!("{row_id}/{cell_id}/{ACTIVE_CELL_KEY}"));
        true
    }

    /// Shared key preview for the Data tab and SQL result grids.
    pub fn grid_key_preview(&mut self, owner: &GridOwner, ev: &KeyEvent, tx: &mut Tx) -> bool {
        // While an inline cell editor is open, keys belong to the editor.
        if let GridOwner::Data(tab_id) = owner
            && self
                .data_tabs
                .get(tab_id)
                .is_some_and(|state| state.editing.is_some())
        {
            let commit_from_picker = {
                let Some(state) = self.data_tabs.get(tab_id) else {
                    return false;
                };
                let Some(editor) = state.editing.as_ref() else {
                    return false;
                };
                if !matches!(editor.kind, crate::data::CellEditorKind::Text(_))
                    && ev.key == Key::Enter
                    && !ev.mods.cmd
                    && !ev.mods.ctrl
                    && !ev.mods.alt
                    && !ev.mods.shift
                {
                    let picker_key = format!(
                        "{}-picker",
                        crate::data::cell_editor_key(editor.row, editor.col)
                    );
                    tx.focused() == Some(picker_key.as_str())
                } else {
                    false
                }
            };
            if commit_from_picker {
                let grid_key = self
                    .data_tabs
                    .get(tab_id)
                    .map(|state| state.grid_key.clone())
                    .unwrap_or_default();
                self.data_commit_edit(tab_id);
                if !grid_key.is_empty() {
                    tx.focus(grid_key, false);
                }
                tx.instant();
                return true;
            }
            return false;
        }
        let (has_selection, selection, has_inspect) = {
            let Some(grid) = grid_ref(self, owner) else {
                return false;
            };
            let selection = grid
                .selection()
                .filter(|_| grid.page().is_some_and(|page| page.page_rows() > 0));
            (selection.is_some(), selection, grid.inspect().is_some())
        };
        if ev.is_command('c') && !ev.mods.alt && !ev.mods.shift {
            if self.grid_copy_selected(owner, tx) {
                tx.instant();
                return true;
            }
            return false;
        }
        if ev.key == Key::Function(2)
            && !ev.mods.cmd
            && !ev.mods.ctrl
            && !ev.mods.alt
            && !ev.mods.shift
        {
            let Some(selection) = selection.filter(|_| has_selection) else {
                return false;
            };
            let GridOwner::Data(tab_id) = owner else {
                return false;
            };
            if self.data_begin_edit(tab_id, selection.row, selection.col) {
                tx.focus(
                    crate::data::cell_editor_key(selection.row, selection.col),
                    false,
                );
                tx.instant();
                return true;
            }
            return false;
        }
        if ev.key == Key::Enter && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt {
            let Some(selection) = selection.filter(|_| has_selection) else {
                return false;
            };
            self.grid_open_inspector(owner, selection.row, selection.col);
            return true;
        }
        if matches!(&ev.key, Key::Text(text) if text == " ")
            && !ev.mods.cmd
            && !ev.mods.ctrl
            && !ev.mods.alt
            && !ev.mods.shift
        {
            let GridOwner::Data(tab_id) = owner else {
                return false;
            };
            let Some(selection) = selection else {
                return false;
            };
            let (can_edit, session_id) = {
                let Some(state) = self.data_tabs.get(tab_id) else {
                    return false;
                };
                (
                    state.can_edit_boolean(selection.row, selection.col),
                    state.session_id,
                )
            };
            let read_write = self
                .conn
                .session(session_id)
                .is_some_and(|session| session.access_mode == db_core::AccessMode::ReadWrite);
            if can_edit && read_write {
                self.data_toggle_boolean(tab_id, selection.row, selection.col);
                tx.instant();
                return true;
            }
            return false;
        }
        if ev.key == Key::Escape {
            if has_inspect {
                self.grid_close_inspector(owner);
                tx.instant();
                return true;
            }
            return false;
        }
        let nav = match ev.key {
            Key::Up if !ev.mods.alt => Some(GridNavKey::ArrowUp),
            Key::Down if !ev.mods.alt => Some(GridNavKey::ArrowDown),
            Key::Left if !ev.mods.alt => Some(GridNavKey::ArrowLeft),
            Key::Right if !ev.mods.alt => Some(GridNavKey::ArrowRight),
            Key::PageUp if !ev.mods.alt => Some(GridNavKey::PageUp),
            Key::PageDown if !ev.mods.alt => Some(GridNavKey::PageDown),
            Key::Home if !ev.mods.alt => Some(GridNavKey::Home),
            Key::End if !ev.mods.alt => Some(GridNavKey::End),
            _ => None,
        };
        if let Some(nav) = nav {
            let ctrl_or_meta = ev.mods.cmd || ev.mods.ctrl || ev.mods.logo;
            return self.grid_move_selection(owner, nav, ctrl_or_meta, tx);
        }
        false
    }

    /// Close the inspector of the active tab's visible grid (Data or SQL
    /// result). Returns whether one was open.
    pub fn grid_close_active_inspector(&mut self) -> bool {
        let Some(tab_id) = self.active_tab_id().map(str::to_string) else {
            return false;
        };
        if let Some(state) = self.data_tabs.get_mut(&tab_id) {
            if state.inspect.is_none() {
                return false;
            }
            state.inspect = None;
            state.inspector_copied = false;
            return true;
        }
        if let Some(sql) = self.sql_tabs.get_mut(&tab_id) {
            let active = sql.active_result;
            let mut closed = false;
            if let Some(outcome) = sql.outcome.as_mut() {
                for (index, result) in outcome.results.iter_mut().enumerate() {
                    if index != active {
                        continue;
                    }
                    if let Some(grid) = result.grid_mut()
                        && grid.inspect.is_some()
                    {
                        grid.inspect = None;
                        grid.inspector_copied = false;
                        closed = true;
                    }
                }
            }
            return closed;
        }
        false
    }

    /// Expire copied toasts of SQL result grids; runs from poll.
    pub fn poll_sql_result_grids(&mut self, now: f64) -> bool {
        let mut changed = false;
        for sql in self.sql_tabs.values_mut() {
            let Some(outcome) = sql.outcome.as_mut() else {
                continue;
            };
            for result in &mut outcome.results {
                if let Some(grid) = result.grid_mut()
                    && grid.copied_until.is_some_and(|until| now >= until)
                {
                    grid.copied_until = None;
                    grid.inspector_copied = false;
                    changed = true;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::PreparedPage;
    use crate::grid::GridColumnKeyMeta;
    use crate::sql_tab::ResultKeys;
    use db_core::{ResultColumn, ResultSet, RowsPage, TableRef};

    fn composite_fk() -> GridForeignKey {
        GridForeignKey {
            schema: "public".into(),
            table: "customers".into(),
            column: Some("id".into()),
            pairs: vec![
                ("tenant_id".into(), "tenant_id".into()),
                ("customer_id".into(), "id".into()),
            ],
        }
    }

    fn source(table: &str, column: &str) -> Option<ColumnSource> {
        Some(ColumnSource {
            table: TableRef {
                schema: "public".into(),
                name: table.into(),
            },
            column: column.into(),
        })
    }

    fn grid(
        columns: &[(&str, &str)],
        rows: &[&[Option<&str>]],
        truncated: Vec<[u32; 2]>,
        fk: GridForeignKey,
        sources: Vec<Option<ColumnSource>>,
        clicked_col: usize,
    ) -> ResultGridState {
        let result_columns = columns
            .iter()
            .map(|(name, type_name)| ResultColumn {
                name: (*name).into(),
                type_name: Some((*type_name).into()),
            })
            .collect();
        let rows: Vec<Vec<Option<String>>> = rows
            .iter()
            .map(|row| row.iter().map(|value| value.map(str::to_string)).collect())
            .collect();
        let row_count = rows.len() as u64;
        let prepared = PreparedPage::from_rows_page(RowsPage {
            result: ResultSet {
                columns: result_columns,
                rows,
                truncated_cells: truncated,
                row_count,
                has_more: false,
            },
            offset: 0,
            limit: row_count as u32,
            elapsed_ms: 0.0,
        });
        let mut grid = ResultGridState::from_prepared(prepared, "grid".into());
        let mut keys = vec![None; columns.len()];
        keys[clicked_col] = Some((
            GridColumnKeyMeta {
                is_primary_key: false,
                foreign_key: Some(fk),
            },
            "bigint".into(),
        ));
        grid.apply_keys(ResultKeys {
            columns: keys,
            sources,
            unique_key: Vec::new(),
        });
        grid
    }

    fn value(text: &str) -> ReferencedRowValue {
        ReferencedRowValue {
            value: Some(text.into()),
            type_name: Some("bigint".into()),
        }
    }

    #[test]
    fn referenced_row_resolves_aliased_composite_partner_by_source() {
        let grid = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), Some("7")]],
            Vec::new(),
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&grid, 0, 0, &composite_fk()),
            Some(vec![value("7"), value("42")])
        );
    }

    #[test]
    fn referenced_row_requires_same_source_partner_once() {
        // Partner column is only present from another table.
        let missing = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), Some("7")]],
            Vec::new(),
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("customers", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&missing, 0, 0, &composite_fk()),
            None
        );
        // No source at all for the partner.
        let unsourced = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), Some("7")]],
            Vec::new(),
            composite_fk(),
            vec![source("orders", "customer_id"), None],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&unsourced, 0, 0, &composite_fk()),
            None
        );

        // Two result columns map to the same partner source (self-join).
        let ambiguous = grid(
            &[("cid", "bigint"), ("t1", "bigint"), ("t2", "bigint")],
            &[&[Some("42"), Some("7"), Some("9")]],
            Vec::new(),
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&ambiguous, 0, 0, &composite_fk()),
            None
        );
    }

    #[test]
    fn referenced_row_rejects_null_and_truncated_cells() {
        let null_partner = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), None]],
            Vec::new(),
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&null_partner, 0, 0, &composite_fk()),
            None
        );
        let null_clicked = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[None, Some("7")]],
            Vec::new(),
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&null_clicked, 0, 0, &composite_fk()),
            None
        );

        let truncated_partner = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), Some("7")]],
            vec![[0, 1]],
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&truncated_partner, 0, 0, &composite_fk()),
            None
        );
        let truncated_clicked = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), Some("7")]],
            vec![[0, 0]],
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        assert_eq!(
            result_referenced_row_values(&truncated_clicked, 0, 0, &composite_fk()),
            None
        );
    }

    #[test]
    fn replace_page_keeps_sources_aligned() {
        let mut grid = grid(
            &[("cid", "bigint"), ("tenant", "bigint")],
            &[&[Some("42"), Some("7")]],
            Vec::new(),
            composite_fk(),
            vec![
                source("orders", "customer_id"),
                source("orders", "tenant_id"),
            ],
            0,
        );
        let prepared = PreparedPage::from_rows_page(RowsPage {
            result: ResultSet {
                columns: vec![
                    ResultColumn {
                        name: "cid".into(),
                        type_name: Some("bigint".into()),
                    },
                    ResultColumn {
                        name: "tenant".into(),
                        type_name: Some("bigint".into()),
                    },
                ],
                rows: vec![vec![Some("43".into()), Some("8".into())]],
                truncated_cells: Vec::new(),
                row_count: 1,
                has_more: false,
            },
            offset: 0,
            limit: 1,
            elapsed_ms: 0.0,
        });
        grid.replace_page(prepared);
        assert_eq!(
            result_referenced_row_values(&grid, 0, 0, &composite_fk()),
            Some(vec![value("8"), value("43")])
        );
    }
}
