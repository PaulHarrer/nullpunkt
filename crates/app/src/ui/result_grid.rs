//! Shared virtualized result grid and inspector view (used by the Data tab and
//! SQL statement results). Reuses the phase-4 `Table`, `GridPage` cell cache,
//! inspector, copy and keyboard navigation through [`GridOwner`].

use std::borrow::Cow;

use db_core::{AccessMode, SortDirection, TableRef};
use rune::{
    Align, Cursor, Drag, El, Key, KeyEvent, OverlayTarget, Phase, ScrollFade, ScrollSpec,
    TextStyle, Tx, col, el, row, text,
};
use rune_kit::{
    Button, ButtonVariant, Cell, ControlSize, DateField, DateLabels, DateTimeField, HourCycle,
    IconButton, IconButtonVariant, Kit, Menu, MenuItem, ScrollBarStyle, Spinner, Table,
    TableColumn, TableStyle, TextInput, Weekday,
};

use crate::data::{
    CellEditor, CellEditorKind, GUTTER_COLUMN_ID, INSPECTOR_MAX_WIDTH, INSPECTOR_MIN_WIDTH,
    cell_editor_key, column_index_from_id,
};
use crate::grid::{
    self, GRID_COLUMN_VIRTUALIZE_THRESHOLD, GRID_GUTTER_WIDTH, GRID_HEADER_HEIGHT,
    GRID_MAX_COLUMN_WIDTH, GRID_MIN_COLUMN_WIDTH, GRID_ROW_HEIGHT, GridCoordinate,
    boolean_cell_value, cell_key,
};
use crate::i18n::{EN, I18N};
use crate::limits::DEFAULT_LIMITS;
use crate::result_grid::{GridOwner, grid_mut, grid_ref};
use crate::state::AppState;
use crate::tabs::TabKind;
use crate::tokens::{KEY_ROUND, LINK_2, Tokens, format_integer};

/// Window-level overlay target that hosts portaled inline cell editors (the
/// date/date-time calendar popovers) so they escape the table's clipping.
pub(crate) const CELL_EDITOR_OVERLAY: OverlayTarget =
    OverlayTarget::new("data-cell-editor-overlay");

fn cell_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(12.5),
        line_height: k.text_size(16.0),
        ..k.ty.mono
    }
}

fn header_name_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(12.5),
        weight: 570.0,
        line_height: k.text_size(16.0),
        ..k.ty.mono
    }
}

fn header_type_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(11.0),
        line_height: k.text_size(14.0),
        ..k.ty.mono
    }
}

pub fn grid_style(k: &Kit) -> TableStyle {
    let t = Tokens::new(k);
    let mut style = TableStyle::from_kit(k);
    style.row_height = GRID_ROW_HEIGHT;
    style.header_height = GRID_HEADER_HEIGHT;
    style.cell_pad = 0.0;
    style.font = cell_font(k);
    style.mono = cell_font(k);
    style.header_font = header_name_font(k);
    style.text = t.text;
    style.muted = t.text_muted;
    style.header_text = t.text_muted;
    style.rule = t.border;
    style.selected = k.c.hover;
    style.stripe = k.c.hover;
    style
}

/// Width of the fade on grid edges that hide more content: one row.
const GRID_EDGE_FADE: f32 = GRID_ROW_HEIGHT;

/// Keyboard navigation scrolls the selected cell just into view; stop short of
/// the edge fade so the selection is never dimmed. `Table` has no setter for
/// this, so it is applied to its built scroll viewport.
fn keep_revealed_cells_clear_of_fade(node: &mut El) -> bool {
    if node.key_ref() == Some("viewport") {
        *node = std::mem::replace(node, el()).scroll_margin(GRID_EDGE_FADE);
        return true;
    }
    node.children
        .iter_mut()
        .any(keep_revealed_cells_clear_of_fade)
}

/// Render the virtualized table + wrap column for `owner`.
pub fn grid_view(s: &AppState, owner: GridOwner, k: &'static Kit, sortable: bool) -> El {
    let Some(grid) = grid_ref(s, &owner) else {
        return loading_grid(k);
    };
    let columns = grid.columns().to_vec();
    let aria_label = match &owner {
        GridOwner::Data(tab_id) => tf!("grid.table.data_a11y", tab = tab_id),
        GridOwner::SqlResult {
            tab_id,
            result_index,
        } => tf!(
            "grid.table.result_a11y",
            number = result_index + 1,
            tab = tab_id
        ),
    };
    let owner_read = owner.clone();
    let owner_write = owner.clone();
    let owner_rows = owner.clone();
    let owner_rowid = owner.clone();
    let mut table = Table::new_opt(
        move |s: &AppState| match &owner_read {
            GridOwner::Data(tab_id) => s.data_tabs.get(tab_id).map(|state| &state.grid),
            GridOwner::SqlResult {
                tab_id,
                result_index,
            } => s
                .sql_tabs
                .get(tab_id)
                .and_then(|state| state.result_grid(*result_index))
                .map(|grid| &grid.grid),
        },
        move |s: &mut AppState| match &owner_write {
            GridOwner::Data(tab_id) => s.data_tabs.get_mut(tab_id).map(|state| &mut state.grid),
            GridOwner::SqlResult {
                tab_id,
                result_index,
            } => s
                .sql_tabs
                .get_mut(tab_id)
                .and_then(|state| state.result_grid_mut(*result_index))
                .map(|grid| &mut grid.grid),
        },
        move |s: &AppState| match &owner_rows {
            GridOwner::Data(tab_id) => s
                .data_tabs
                .get(tab_id)
                .and_then(|state| state.page.as_ref())
                .map_or(0, |page| page.page_rows()),
            GridOwner::SqlResult {
                tab_id,
                result_index,
            } => s
                .sql_tabs
                .get(tab_id)
                .and_then(|state| state.result_grid(*result_index))
                .and_then(|grid| grid.page.as_ref())
                .map_or(0, |page| page.page_rows()),
        },
        move |s: &AppState, row| -> Cow<'_, str> {
            let page = match &owner_rowid {
                GridOwner::Data(tab_id) => s
                    .data_tabs
                    .get(tab_id)
                    .and_then(|state| state.page.as_ref()),
                GridOwner::SqlResult {
                    tab_id,
                    result_index,
                } => s
                    .sql_tabs
                    .get(tab_id)
                    .and_then(|state| state.result_grid(*result_index))
                    .and_then(|grid| grid.page.as_ref()),
            };
            let Some(page) = page else {
                return Cow::Borrowed("");
            };
            if row < page.page_rows() {
                Cow::Borrowed(page.row_id(row))
            } else {
                Cow::Borrowed("")
            }
        },
    )
    .name(aria_label)
    .style(grid_style(k))
    .selectable_cells(true)
    .scroll_wide(true)
    .virtual_columns(columns.len() > GRID_COLUMN_VIRTUALIZE_THRESHOLD)
    .frozen_columns(1)
    .scroll_bar_styled(ScrollBarStyle::from_kit(k).row_pitch(GRID_ROW_HEIGHT))
    .scroll_fade(ScrollFade::strength(GRID_EDGE_FADE))
    .virtual_overscan(0.5, 0.25)
    .column(
        TableColumn::new(GUTTER_COLUMN_ID, "#")
            .label(t!("grid.table.row_a11y"))
            .width(GRID_GUTTER_WIDTH)
            .min(GRID_GUTTER_WIDTH)
            .max(GRID_GUTTER_WIDTH)
            .resizable(false)
            .align(Align::End)
            .row_header(true),
    );
    for (index, meta) in columns.iter().enumerate() {
        let mut column = TableColumn::new(format!("c{index}"), meta.name.clone())
            .width(grid::compute_initial_column_width(meta))
            .min(GRID_MIN_COLUMN_WIDTH)
            .max(GRID_MAX_COLUMN_WIDTH);
        if sortable {
            column = column.sortable();
        }
        table = table.column(column);
    }

    let cell_owner = owner.clone();
    let header_owner = owner.clone();
    let sort_owner = owner.clone();
    let fit_owner = owner.clone();
    let resize_owner = owner.clone();
    let reorder_owner = owner.clone();
    table = table
        .header_cell(move |s: &AppState, col_id: &str, k: &Kit| {
            header_cell(s, &header_owner, col_id, k)
        })
        .cell(move |s: &AppState, row, col_id| grid_cell(s, &cell_owner, row, col_id, k))
        .on_sort(
            move |s: &mut AppState, col_id: &str, _dir, tx: &mut Tx| match &sort_owner {
                GridOwner::Data(tab_id) => s.data_sort_click(tab_id, col_id, tx),
                GridOwner::SqlResult {
                    tab_id,
                    result_index,
                } => s.sql_sort_click(tab_id, *result_index, col_id, tx),
            },
        )
        .on_column_fit(
            move |s: &mut AppState, col_id: &str, _tx: &mut Tx| match &fit_owner {
                GridOwner::Data(tab_id) => s.data_column_fit(tab_id, col_id),
                GridOwner::SqlResult { .. } => s.grid_column_fit(&fit_owner, col_id),
            },
        )
        .on_column_resize_end({
            let owner = resize_owner.clone();
            move |s: &mut AppState, changes: &[(&str, f32)], _tx: &mut Tx| {
                if let GridOwner::Data(tab_id) = &owner {
                    s.data_store_resize_end(tab_id, changes);
                } else {
                    let _ = changes;
                }
            }
        })
        .on_reorder(move |s: &mut AppState, _from, _to, _tx: &mut Tx| {
            if let GridOwner::Data(tab_id) = &reorder_owner {
                s.data_store_order(tab_id);
            }
        });

    // Auto-pagination: when the loaded window's last row scrolls on screen,
    // ask the Data tab to append the next page (no-op when the setting is off
    // or the window is exhausted).
    if let GridOwner::Data(tab_id) = &owner {
        let tab_id = tab_id.clone();
        table = table.row(move |s: &AppState, index: usize, row_el: El| {
            if !s.grid_prefs.prefs().auto_paginate {
                return row_el;
            }
            let Some(state) = s.data_tabs.get(&tab_id) else {
                return row_el;
            };
            let Some(page) = state.page.as_ref() else {
                return row_el;
            };
            if index + 1 != page.page_rows() || !page.has_more {
                return row_el;
            }
            let tab_id = tab_id.clone();
            row_el.on_visible(move |s: &mut AppState, visible: bool, _tx: &mut Tx| {
                if visible {
                    s.data_load_more(&tab_id);
                }
            })
        });
    }

    let mut table_el = table.build(s, k).grow(1.0).min_h(0.0).min_w(0.0);
    keep_revealed_cells_clear_of_fade(&mut table_el);

    let layout_owner = owner.clone();
    let key_owner = owner.clone();
    let wrap_key = match &owner {
        GridOwner::Data(_) => "data-grid-wrap".to_string(),
        GridOwner::SqlResult { .. } => format!("sql-grid-wrap-{}", owner.key()),
    };
    let copied = grid.copied_until().is_some();
    let toast_key = match &owner {
        GridOwner::Data(_) => "data-copied-toast".to_string(),
        GridOwner::SqlResult { .. } => format!("sql-copied-toast-{}", owner.key()),
    };
    let mut body = col()
        .key(wrap_key)
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .on_layout_tx(move |s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
            if let Some(mut grid) = grid_mut(s, &layout_owner) {
                grid.set_grid_height(rect[3]);
            }
            tx.live_only();
        })
        .on_key_preview(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            s.grid_key_preview(&key_owner, ev, tx)
        })
        .child(table_el);

    if copied {
        body = body.child(
            row()
                .key(toast_key)
                .pin(None, Some(14.0), None, Some(14.0))
                .px(8.0)
                .py(3.0)
                .radius(Tokens::new(k).radius_sm)
                .fill(k.c.layer_02)
                .border(1.0, Tokens::new(k).border)
                .role("status")
                .child(
                    text(t!("grid.table.copied").to_string())
                        .font(k.ty.text_xsmall)
                        .color(Tokens::new(k).text_muted),
                )
                .a11y_hidden(),
        );
    }
    body
}

/// Mount the open right-click cell menu of `tab_id`'s grid. Built outside the
/// grid because SQL results render inside a memo.
pub fn cell_menu(s: &AppState, tab_id: &str, k: &'static Kit, layer: &mut Vec<El>) {
    let Some(menu) = s
        .cell_menu
        .as_ref()
        .filter(|menu| menu.owner.tab_id() == tab_id)
    else {
        return;
    };
    let Some(grid) = grid_ref(s, &menu.owner) else {
        return;
    };
    let owner = menu.owner.clone();
    let query_target = grid
        .selection()
        .and_then(|selection| grid.columns().get(selection.col))
        .and_then(|column| column.foreign_key.as_ref())
        .map(|fk| (fk.schema.clone(), fk.table.clone()));
    let can_query = query_target
        .as_ref()
        .is_some_and(|_| s.grid_can_open_referenced_row(&menu.owner));
    let mut menu_el = Menu::new("grid-cell-menu")
        .label(t!("grid.table.cell_menu_a11y"))
        .open(true)
        .at(menu.point.x, menu.point.y)
        .focus_return(grid.grid_key())
        .item(
            MenuItem::new(t!("common.action.copy"))
                .key("grid-cell-copy")
                .on_select_tx({
                    let owner = owner.clone();
                    move |s: &mut AppState, tx: &mut Tx| {
                        s.grid_copy_selected(&owner, tx);
                        s.cell_menu = None;
                        tx.instant();
                    }
                }),
        );
    if let Some((schema, table)) = query_target {
        let query_owner = owner.clone();
        menu_el = menu_el.item(
            MenuItem::new(tf!(
                "grid.table.query_referenced",
                schema = schema,
                table = table
            ))
            .key("grid-cell-open-referenced")
            .aria_disabled(!can_query)
            .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                s.grid_open_referenced_row(&query_owner, tx);
                s.cell_menu = None;
                tx.instant();
            }),
        );
    }
    menu_el
        .on_close(|s: &mut AppState| s.cell_menu = None)
        .build_overlay(k, layer);
}

fn loading_grid(k: &'static Kit) -> El {
    let t = Tokens::new(k);
    col()
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .child(Spinner::new().size(16.0).color(t.icon_muted).build(k))
        .child(
            text(t!("grid.loading_rows").to_string())
                .font(k.ty.body)
                .color(t.text_muted),
        )
}

fn header_cell(s: &AppState, owner: &GridOwner, col_id: &str, k: &Kit) -> Option<El> {
    let grid = grid_ref(s, owner)?;
    let t = Tokens::new(k);
    if col_id == GUTTER_COLUMN_ID {
        return Some(
            row()
                .key("row-header-inner")
                .w_full()
                .h_full()
                .px(8.0)
                .center_y()
                .justify_end()
                .child(
                    text("#".to_string())
                        .font(header_type_font(k))
                        .color(t.text_faint),
                ),
        );
    }
    let index = column_index_from_id(col_id)?;
    let meta = grid.columns().get(index)?;
    let mut name_row = row()
        .key("header-name-row")
        .gap(4.0)
        .center_y()
        .min_w(0.0)
        .shrink();
    let fk_button = |key: String,
                     icon: &'static rune::Icon,
                     color: rune::Color,
                     fk: &crate::grid::GridForeignKey| {
        let owner = GridOwner::clone(owner);
        let target = TableRef {
            schema: fk.schema.clone(),
            name: fk.table.clone(),
        };
        let label = tf!(
            "grid.table.open_referenced",
            schema = fk.schema,
            table = fk.table
        );
        let help = match &fk.column {
            Some(column) => tf!(
                "grid.table.foreign_key_column_help",
                schema = fk.schema,
                table = fk.table,
                column = column
            ),
            None => tf!(
                "grid.table.foreign_key_help",
                schema = fk.schema,
                table = fk.table
            ),
        };
        let hover = t.hover;
        let radius = t.radius_sm;
        el().key(key)
            .size(12.0, 12.0)
            .center()
            .shrink()
            .radius(radius)
            .role("button")
            .label(label)
            .help(help)
            .cursor(Cursor::Pointer)
            .focusable(true)
            .hover_fill(hover)
            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                let session_id = match &owner {
                    GridOwner::Data(tab_id) => {
                        s.data_tabs.get(tab_id).map(|state| state.session_id)
                    }
                    GridOwner::SqlResult { tab_id, .. } => {
                        s.sql_tabs.get(tab_id).map(|state| state.session_id)
                    }
                };
                match session_id {
                    Some(session_id) => {
                        s.sidebar_open_table(session_id, TabKind::Data, target.clone(), None);
                    }
                    None => {
                        s.open_table(TabKind::Data, target.clone(), None);
                    }
                }
                tx.instant();
            })
            .child(rune::icon(icon, 12.0).color(color).a11y_hidden())
    };
    if meta.is_primary_key {
        name_row = name_row.child(rune::icon(&KEY_ROUND, 12.0).color(t.accent).a11y_hidden());
    } else if let Some(fk) = &meta.foreign_key {
        name_row = name_row.child(fk_button(
            format!("fk-key-{col_id}"),
            &KEY_ROUND,
            t.warning,
            fk,
        ));
    }
    if let Some(fk) = &meta.foreign_key {
        name_row = name_row.child(fk_button(
            format!("fk-link-{col_id}"),
            &LINK_2,
            t.warning,
            fk,
        ));
    }
    name_row = name_row.child(
        text(meta.name.clone())
            .font(header_name_font(k))
            .color(t.text)
            .truncate()
            .shrink()
            .min_w(0.0),
    );
    let mut stack = col()
        .key("header-inner")
        .w_full()
        .min_w(0.0)
        .shrink()
        .justify_center()
        .px(8.0)
        .child(name_row);
    if let Some(type_name) = meta
        .type_name
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        stack = stack.child(
            text(type_name.to_string())
                .font(header_type_font(k))
                .color(t.text_faint)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }
    match sort_indicator(s, owner, index, &meta.name, k) {
        Some(indicator) => Some(
            row()
                .key("header-sorted")
                .w_full()
                .min_w(0.0)
                .center_y()
                .child(stack.grow(1.0))
                .child(indicator),
        ),
        None => Some(stack),
    }
}

/// Sort arrow of a sorted column, with its priority number once more than one
/// term is sorted. The Data tab sorts by name, SQL results by column index.
fn sort_indicator(
    s: &AppState,
    owner: &GridOwner,
    column_index: usize,
    column: &str,
    k: &Kit,
) -> Option<El> {
    let (index, direction, count, key) = match owner {
        GridOwner::Data(tab_id) => {
            let sort = &s.data_tabs.get(tab_id)?.sort;
            let index = sort.iter().position(|spec| spec.column == column)?;
            (index, sort[index].direction, sort.len(), column.to_string())
        }
        GridOwner::SqlResult {
            tab_id,
            result_index,
        } => {
            let grid = s.sql_tabs.get(tab_id)?.result_grid(*result_index)?;
            let sort = grid.sort.as_ref()?;
            let index = sort
                .iter()
                .position(|term| term.column == Some(column_index))?;
            let key = crate::data::column_id(column_index);
            (index, sort[index].direction, sort.len(), key)
        }
    };
    let t = Tokens::new(k);
    let glyph = match direction {
        SortDirection::Asc => k.glyph.chevron_up,
        SortDirection::Desc => k.glyph.chevron_down,
    };
    let priority = index + 1;
    let label = match (direction, count > 1) {
        (SortDirection::Asc, false) => t!("grid.table.sorted_ascending").to_string(),
        (SortDirection::Desc, false) => t!("grid.table.sorted_descending").to_string(),
        (SortDirection::Asc, true) => {
            tf!("grid.table.sorted_ascending_priority", priority = priority)
        }
        (SortDirection::Desc, true) => {
            tf!("grid.table.sorted_descending_priority", priority = priority)
        }
    };
    let mut indicator = row()
        .key(format!("sort-{key}"))
        .pr(6.0)
        .center_y()
        .role("img")
        .label(label)
        .child(
            rune::icon(glyph, k.text_size(14.0))
                .color(t.text)
                .a11y_hidden(),
        );
    if count > 1 {
        indicator = indicator.child(
            text(format_args!("{priority}"))
                .font(header_type_font(k))
                .color(t.text_muted)
                .a11y_hidden(),
        );
    }
    Some(indicator)
}

/// Draw the cell's right and bottom grid line unless turned off in settings.
/// Borders take no layout space, so toggling never shifts the content.
fn with_grid_lines(s: &AppState, t: &Tokens, cell: El) -> El {
    if s.grid_prefs.prefs().grid_lines {
        cell.border_sides([0.0, 1.0, 1.0, 0.0], t.border)
    } else {
        cell
    }
}

fn grid_cell(
    s: &AppState,
    owner: &GridOwner,
    row_index: usize,
    col_id: &str,
    k: &'static Kit,
) -> Cell {
    let t = Tokens::new(k);
    let Some(grid) = grid_ref(s, owner) else {
        return Cell::text("");
    };
    let Some(page) = grid.page() else {
        return Cell::text("");
    };
    if col_id == GUTTER_COLUMN_ID {
        let row_number = page.offset as usize + row_index + 1;
        let gutter = row()
            .key("gutter-cell")
            .w_full()
            .h_full()
            .px(8.0)
            .center_y()
            .justify_end()
            .child(
                text(format_args!("{row_number}"))
                    .font(t.numeric)
                    .color(t.text_faint),
            );
        return Cell::el(with_grid_lines(s, &t, gutter));
    }
    let Some(col_index) = column_index_from_id(col_id) else {
        return Cell::text("");
    };
    let Some(ui_cell) = page.cell(row_index, col_index) else {
        return Cell::text("");
    };
    let selected = grid.selection() == Some(GridCoordinate::new(row_index, col_index));
    let inspected = grid.inspect() == Some(GridCoordinate::new(row_index, col_index));
    let numeric = page.numeric.get(col_index).copied().unwrap_or(false);
    let is_boolean = page.boolean.get(col_index).copied().unwrap_or(false);
    let server_truncated = page.is_truncated(row_index, col_index);
    let key = cell_key(row_index, col_index);
    let override_value = grid.override_value(key);
    let pending = grid.pending(key);
    let override_text: Option<&str> = override_value.and_then(|value| value.as_deref());
    let override_null = override_value.is_some_and(|value| value.is_none());
    let is_null = if override_value.is_some() {
        override_null
    } else {
        ui_cell.is_null()
    };
    let editing_here = match owner {
        GridOwner::Data(tab_id) => s
            .data_tabs
            .get(tab_id)
            .and_then(|state| state.editing_at(row_index, col_index))
            .map(|editor| (tab_id.as_str(), editor)),
        GridOwner::SqlResult { .. } => None,
    };

    let content = if let Some((tab_id, editor)) = editing_here {
        row()
            .key("cell-editor-body")
            .w_full()
            .h_full()
            .min_w(0.0)
            .center_y()
            .child(build_cell_editor(
                s, tab_id, row_index, col_index, editor, k,
            ))
    } else {
        let mut content = row()
            .key("cell-body")
            .w_full()
            .h_full()
            .px(8.0)
            .center_y()
            .gap(4.0)
            .min_w(0.0)
            .shrink();
        let display = ui_cell.display();
        if is_null {
            content = content.child(
                text("NULL".to_string())
                    .font(cell_font(k).italic())
                    .color(t.text_faint)
                    .truncate()
                    .shrink()
                    .min_w(0.0),
            );
        } else if is_boolean {
            let raw_text = if override_value.is_some() {
                override_text
            } else {
                ui_cell.raw()
            };
            let checked = raw_text.and_then(boolean_cell_value).unwrap_or(false);
            if s.grid_prefs.prefs().boolean_toggles {
                if numeric {
                    content = content.justify_end();
                }
                content = content.child(boolean_switch(
                    s, owner, grid, k, checked, row_index, col_index, pending,
                ));
            } else {
                let color = if s.grid_prefs.prefs().color_booleans {
                    if checked { t.success } else { t.danger }
                } else {
                    t.text
                };
                if numeric {
                    content = content.justify_end();
                }
                content = content.child(
                    text(if checked { "true" } else { "false" }.to_string())
                        .font(cell_font(k))
                        .color(color)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                );
            }
        } else if let Some(value) = override_text {
            let text_el = text(value.to_string())
                .font(cell_font(k))
                .color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0)
                .selectable(true)
                .selection_color(k.selection());
            if numeric {
                content = content.justify_end().child(text_el);
            } else {
                content = content.child(text_el);
            }
        } else if let Some(display) = display {
            let text_el = text(display.clone())
                .font(cell_font(k))
                .color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0)
                .selectable(true)
                .selection_color(k.selection());
            if numeric {
                content = content.justify_end().child(text_el);
            } else {
                content = content.child(text_el);
            }
        }
        if server_truncated {
            content = content.child(
                text("…".to_string())
                    .font(header_type_font(k))
                    .color(t.text_faint)
                    .px(3.0)
                    .border(1.0, t.border_strong)
                    .radius(t.radius_sm)
                    .shrink()
                    .help(t!("grid.table.truncated_help")),
            );
        }
        if pending && !is_boolean {
            content = content.opacity(0.5);
        }
        content
    };

    let grid_key = grid.grid_key().to_string();
    let press_owner = owner.clone();
    let double_owner = owner.clone();
    let press_grid = grid_key.clone();
    let double_grid = grid_key;
    let mut cell_el = row()
        .key(if selected {
            crate::data::ACTIVE_CELL_KEY
        } else {
            "cell"
        })
        .w_full()
        .h_full()
        .min_w(0.0)
        .fill(if selected {
            k.alpha(t.accent, if k.dark { 0.22 } else { 0.16 })
        } else {
            rune::Color::TRANSPARENT
        })
        .on_background_press(move |s: &mut AppState, tx: &mut Tx| {
            s.grid_select_cell(&press_owner, row_index, col_index);
            tx.focus(press_grid.clone(), false);
        })
        .on_double_press(move |s: &mut AppState, tx: &mut Tx| {
            if let GridOwner::Data(tab_id) = &double_owner
                && s.data_begin_edit(tab_id, row_index, col_index)
            {
                tx.focus(cell_editor_key(row_index, col_index), false);
                tx.instant();
                return;
            }
            s.grid_open_inspector(&double_owner, row_index, col_index);
            tx.focus(double_grid.clone(), false);
        })
        .child(content);
    cell_el = with_grid_lines(s, &t, cell_el);
    // An open inline editor keeps its own text-field menu.
    if editing_here.is_none() {
        let menu_owner = owner.clone();
        cell_el = cell_el.on_secondary_press(move |s: &mut AppState, point, tx: &mut Tx| {
            s.grid_open_cell_menu(&menu_owner, row_index, col_index, point);
            tx.instant();
        });
    }
    if selected {
        cell_el = cell_el.outline(1.0, -1.0, t.accent);
    }
    if inspected {
        cell_el = cell_el.child(
            el().pin(Some(0.0), Some(0.0), None, Some(0.0))
                .h(2.0)
                .fill(t.accent)
                .a11y_hidden(),
        );
    }
    Cell::el(cell_el)
}

/// Build the in-place editor element for a Data-tab cell.
fn build_cell_editor(
    s: &AppState,
    tab_id: &str,
    row_index: usize,
    col: usize,
    editor: &CellEditor,
    k: &'static Kit,
) -> El {
    let Some(state) = s.data_tabs.get(tab_id) else {
        return rune::row();
    };
    let grid_key = state.grid_key.clone();
    let column_name = state
        .columns
        .get(col)
        .map(|column| column.name.clone())
        .unwrap_or_default();
    let grid_key = (!grid_key.is_empty()).then_some(grid_key);
    let editor_key = cell_editor_key(row_index, col);
    let label = tf!("grid.table.edit_a11y", column = column_name);
    match &editor.kind {
        CellEditorKind::Text(edit) => {
            let tab_edit = tab_id.to_string();
            let tab_key = tab_id.to_string();
            let tab_blur = tab_id.to_string();
            TextInput::new(edit.as_ref())
                .label(label)
                .width(None)
                .height(grid::GRID_ROW_HEIGHT)
                .text_style(cell_font(k))
                .select_all_on_focus(true)
                .on_edit_opt(move |s: &mut AppState| s.cell_editor_text(&tab_edit))
                .on_key_preview(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                    let grid_key = grid_key.clone();
                    match ev.key {
                        Key::Enter
                            if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift =>
                        {
                            s.data_commit_edit(&tab_key);
                            if let Some(grid_key) = grid_key {
                                tx.focus(grid_key, false);
                            }
                            tx.instant();
                            true
                        }
                        Key::Escape => {
                            s.data_cancel_edit(&tab_key);
                            if let Some(grid_key) = grid_key {
                                tx.focus(grid_key, false);
                            }
                            tx.instant();
                            true
                        }
                        _ => false,
                    }
                })
                .on_blur(move |s: &mut AppState, _tx: &mut Tx| {
                    s.data_commit_edit(&tab_blur);
                })
                .build(k)
                .key(editor_key)
        }
        CellEditorKind::Date(date_state) => {
            let tab_edit = tab_id.to_string();
            let tab_key = tab_id.to_string();
            let tab_dirty = tab_id.to_string();
            let tab_focus = tab_id.to_string();
            let tab_open = tab_id.to_string();
            let mut field = DateField::new(date_state)
                .key(editor_key.clone())
                .label(label)
                .height(grid::GRID_ROW_HEIGHT)
                .width(None)
                .text_style(cell_font(k))
                .allow_empty(true)
                .on_edit(move |s: &mut AppState| s.cell_editor_date_lens(&tab_edit))
                .on_change(move |s: &mut AppState, _value| {
                    s.cell_editor_mark_dirty(&tab_dirty);
                })
                .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                    let grid_key = grid_key.clone();
                    match ev.key {
                        Key::Enter
                            if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift =>
                        {
                            s.data_commit_edit(&tab_key);
                            if let Some(grid_key) = grid_key {
                                tx.focus(grid_key, false);
                            }
                            tx.instant();
                            true
                        }
                        Key::Escape => {
                            if s.data_tabs
                                .get(&tab_open)
                                .is_some_and(|state| state.editing_picker_open())
                            {
                                return false;
                            }
                            s.data_cancel_edit(&tab_key);
                            if let Some(grid_key) = grid_key {
                                tx.focus(grid_key, false);
                            }
                            tx.instant();
                            true
                        }
                        _ => false,
                    }
                })
                .on_focus_change(move |s: &mut AppState, focused: bool, _tx: &mut Tx| {
                    if !focused
                        && !s
                            .data_tabs
                            .get(&tab_focus)
                            .is_some_and(|state| state.editing_picker_open())
                    {
                        s.data_commit_edit(&tab_focus);
                    }
                });
            if let Some(labels) = date_labels_in(I18N.locale()) {
                field = field.labels(labels).first_day_of_week(Weekday::Monday);
            }
            let mut layer = Vec::new();
            let field_el = field.build(k, &mut layer);
            let mut field_el = compact_inline_datetime_field(field_el, &editor_key);
            for overlay in layer {
                field_el = field_el.portal(CELL_EDITOR_OVERLAY, overlay);
            }
            field_el
        }
        CellEditorKind::DateTime(datetime_state, _) => {
            let tab_edit = tab_id.to_string();
            let tab_key = tab_id.to_string();
            let tab_dirty = tab_id.to_string();
            let tab_focus = tab_id.to_string();
            let tab_open = tab_id.to_string();
            let mut field = DateTimeField::new(datetime_state)
                .key(editor_key.clone())
                .label(label)
                .hour_cycle(HourCycle::H24)
                .show_seconds(true)
                .height(grid::GRID_ROW_HEIGHT)
                .width(None)
                .text_style(cell_font(k))
                .allow_empty(true)
                .on_edit(move |s: &mut AppState| s.cell_editor_datetime_lens(&tab_edit))
                .on_change(move |s: &mut AppState, _value| {
                    s.cell_editor_mark_dirty(&tab_dirty);
                })
                .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                    let grid_key = grid_key.clone();
                    match ev.key {
                        Key::Enter
                            if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift =>
                        {
                            s.data_commit_edit(&tab_key);
                            if let Some(grid_key) = grid_key {
                                tx.focus(grid_key, false);
                            }
                            tx.instant();
                            true
                        }
                        Key::Escape => {
                            if s.data_tabs
                                .get(&tab_open)
                                .is_some_and(|state| state.editing_picker_open())
                            {
                                return false;
                            }
                            s.data_cancel_edit(&tab_key);
                            if let Some(grid_key) = grid_key {
                                tx.focus(grid_key, false);
                            }
                            tx.instant();
                            true
                        }
                        _ => false,
                    }
                })
                .on_focus_change(move |s: &mut AppState, focused: bool, _tx: &mut Tx| {
                    if !focused
                        && !s
                            .data_tabs
                            .get(&tab_focus)
                            .is_some_and(|state| state.editing_picker_open())
                    {
                        s.data_commit_edit(&tab_focus);
                    }
                });
            if let Some(labels) = date_labels_in(I18N.locale()) {
                field = field.labels(labels).first_day_of_week(Weekday::Monday);
            }
            let mut layer = Vec::new();
            let field_el = field.build_with_picker(k, &mut layer);
            let mut field_el = compact_inline_datetime_field(field_el, &editor_key);
            for overlay in layer {
                field_el = field_el.portal(CELL_EDITOR_OVERLAY, overlay);
            }
            field_el
        }
    }
}

/// Names and accessible labels of the date editors in `locale`; `None` keeps
/// Rune's English. Display only: the written value is always ISO.
fn date_labels_in(locale: usize) -> Option<DateLabels> {
    if locale == EN {
        return None;
    }
    let formats = rune_i18n::LocaleFormats::new(I18N.locales()[locale].tag());
    let text = |key| I18N.text_in(locale, key);
    Some(
        DateLabels::from_locale(&formats)
            .prev_year(text(tkey!("grid.date.prev_year")))
            .prev_month(text(tkey!("grid.date.prev_month")))
            .next_month(text(tkey!("grid.date.next_month")))
            .next_year(text(tkey!("grid.date.next_year")))
            .calendar(text(tkey!("grid.date.calendar")))
            .choose_date(text(tkey!("grid.date.choose_date")))
            .year(text(tkey!("grid.date.year")))
            .month(text(tkey!("grid.date.month")))
            .day(text(tkey!("grid.date.day")))
            .hour(text(tkey!("grid.date.hour")))
            .minute(text(tkey!("grid.date.minute")))
            .second(text(tkey!("grid.date.second")))
            .empty(text(tkey!("grid.date.empty"))),
    )
}

/// Make a `DateField` / `DateTimeField` fit a grid cell:
/// - the field row keeps compact padding and a small gap before its trailing
///   picker button so the icon keeps its own reserved slot at the cell edge;
/// - the segments row clips its children (never painting digits underneath the
///   trailing calendar icon when the column is narrow) and drops inter-segment
///   gap/padding so the date reads compactly as `1960-10-18` (`13:45:59`), with
///   only a small gap around the date/time divider.
fn compact_inline_datetime_field(mut el: El, editor_key: &str) -> El {
    fn visit(node: &mut El, editor_key: &str) {
        if node.key_ref() == Some(editor_key) {
            node.set_pl(2.0);
            node.set_pr(2.0);
            node.set_gap(2.0);
        }
        if node.key_ref() == Some("segments") {
            node.set_gap(0.0);
            node.set_clip_soft(0.0);
            for child in &mut node.children {
                match child.key_ref() {
                    Some("divider") => {
                        child.set_mx(2.0);
                    }
                    Some(key) if key.starts_with(editor_key) => {
                        child.set_min_w(0.0);
                        child.set_px(0.0);
                    }
                    _ => {}
                }
            }
        }
        for child in &mut node.children {
            visit(child, editor_key);
        }
    }
    visit(&mut el, editor_key);
    el
}

#[allow(clippy::too_many_arguments)]
fn boolean_switch(
    s: &AppState,
    owner: &GridOwner,
    grid: crate::result_grid::GridRef<'_>,
    k: &'static Kit,
    checked: bool,
    row_index: usize,
    col: usize,
    pending: bool,
) -> El {
    let t = Tokens::new(k);
    let color_booleans = s.grid_prefs.prefs().color_booleans;
    let editable = grid.can_edit_boolean(row_index, col)
        && match owner {
            GridOwner::Data(tab_id) => {
                let session_id = s.data_tabs.get(tab_id).map(|state| state.session_id);
                session_id.is_some_and(|session_id| {
                    s.conn
                        .session(session_id)
                        .is_some_and(|session| session.access_mode == AccessMode::ReadWrite)
                })
            }
            GridOwner::SqlResult { .. } => false,
        };
    let (border, fill, thumb) = if checked {
        let ink = if color_booleans {
            k.c.success.icon
        } else {
            t.accent
        };
        (ink, ink, k.c.white)
    } else if color_booleans {
        (k.c.danger.fg, k.c.danger.bg, k.c.danger.fg)
    } else {
        (t.border_strong, k.c.layer_02, t.text_muted)
    };
    let mut track = row()
        .key(format!("boolean-switch-{row_index}-{col}"))
        .role("switch")
        .w(26.0)
        .h(14.0)
        .shrink()
        .radius(7.0)
        .border(1.0, border)
        .fill(fill)
        .px(2.0)
        .center_y()
        .child(el().size(10.0, 10.0).radius(5.0).fill(thumb));
    if checked {
        track = track.justify_end();
    } else {
        track = track.justify_start();
    }
    if !editable || pending {
        track = track.opacity(if pending { 0.5 } else { 0.7 });
    }
    let label = format!(
        "{}: {}",
        grid.columns()
            .get(col)
            .map_or("", |meta| meta.name.as_str()),
        checked
    );
    track = track.label(label).help(if pending {
        t!("grid.table.saving")
    } else if editable {
        if checked {
            t!("grid.table.set_false")
        } else {
            t!("grid.table.set_true")
        }
    } else {
        t!("grid.table.read_only")
    });
    if let GridOwner::Data(tab_id) = owner
        && editable
        && !pending
    {
        let click_tab = tab_id.clone();
        track = track.on_press(move |s: &mut AppState, tx: &mut Tx| {
            if s.data_tabs
                .get(&click_tab)
                .is_some_and(|state| state.can_edit_boolean(row_index, col))
            {
                let read_write = s
                    .data_tabs
                    .get(&click_tab)
                    .map(|state| state.session_id)
                    .and_then(|session_id| s.conn.session(session_id))
                    .is_some_and(|session| session.access_mode == AccessMode::ReadWrite);
                if read_write {
                    s.data_select_cell(&click_tab, row_index, col);
                    s.data_toggle_boolean(&click_tab, row_index, col);
                    tx.instant();
                }
            }
        });
    }
    track
}

/// Shared inspector panel for a grid.
pub fn inspector(s: &AppState, owner: &GridOwner, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let Some(grid) = grid_ref(s, owner) else {
        return col();
    };
    let width = grid
        .inspector_width()
        .clamp(INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH);
    let drag_owner = owner.clone();
    let key_owner = owner.clone();
    let close_owner = owner.clone();
    let copy_owner = owner.clone();

    let handle = el()
        .key("inspector-resize")
        .w(4.0)
        .h_full()
        .shrink()
        .cursor(Cursor::ResizeEw)
        .focusable(true)
        .role("separator")
        .label(t!("grid.inspector.resize_a11y"))
        .hover_fill(t.hover)
        .press_fill(t.pressed)
        .on_drag(move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| {
            let Some(mut grid) = grid_mut(s, &drag_owner) else {
                return;
            };
            match d.phase {
                Phase::Down => grid.set_inspector_drag_start(Some(grid.inspector_width())),
                Phase::Move => {
                    let start = grid
                        .inspector_drag_start()
                        .unwrap_or_else(|| grid.inspector_width());
                    grid.set_inspector_width(
                        (start - d.dx)
                            .clamp(INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH)
                            .round(),
                    );
                    tx.instant();
                }
                Phase::Up => grid.set_inspector_drag_start(None),
            }
        })
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            let Some(mut grid) = grid_mut(s, &key_owner) else {
                return false;
            };
            let current = grid.inspector_width();
            let next = match ev.key {
                Key::Left => Some((current + 16.0).min(INSPECTOR_MAX_WIDTH)),
                Key::Right => Some((current - 16.0).max(INSPECTOR_MIN_WIDTH)),
                Key::Home => Some(INSPECTOR_MIN_WIDTH),
                Key::End => Some(INSPECTOR_MAX_WIDTH),
                _ => None,
            };
            if let Some(next) = next {
                grid.set_inspector_width(next.round());
                tx.instant();
                true
            } else {
                false
            }
        });

    let header = row()
        .key("inspector-header")
        .w_full()
        .h(34.0)
        .shrink()
        .px(10.0)
        .center_y()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            text(t!("grid.inspector.title").to_string())
                .font(t.micro)
                .color(t.text_faint),
        )
        .child(
            IconButton::new(&rune_theme_opencode::icons::XMARK_SMALL)
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostMuted)
                .label(t!("grid.inspector.close_a11y"))
                .help(t!("grid.inspector.close_help"))
                .on_press(move |s: &mut AppState| {
                    s.grid_close_inspector(&close_owner);
                })
                .build(k)
                .key("inspector-close"),
        );

    let mut body = col()
        .key("inspector-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .padding(10.0)
        .gap(10.0);

    let Some((column, row_index, value, truncated)) = grid.inspector_value() else {
        return row().child(handle).child(
            col()
                .key("grid-inspector")
                .w(width)
                .h_full()
                .shrink()
                .fill(k.c.layer_01)
                .child(header),
        );
    };
    let row_number = grid.page_offset() as usize + row_index + 1;

    body = body.child(
        col()
            .w_full()
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(column.name.clone())
                    .font(header_name_font(k))
                    .color(t.text)
                    .wrap(),
            )
            .child(
                text(
                    column
                        .type_name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| t!("grid.inspector.type_unknown").to_string()),
                )
                .font(cell_font(k))
                .color(t.text_faint)
                .wrap(),
            ),
    );

    let meta_row = |label: &str, value_el: El| -> El {
        row()
            .gap(8.0)
            .items_start()
            .child(
                text(label.to_string())
                    .font(k.ty.ui_compact)
                    .color(t.text_faint)
                    .w(72.0)
                    .shrink(),
            )
            .child(value_el)
    };
    let length_label = match &value {
        Some(text_value) => tf!(
            "grid.inspector.chars",
            count = format_integer(text_value.chars().count() as i64)
        ),
        None => "—".to_string(),
    };
    body = body.child(
        col()
            .key("inspector-meta")
            .w_full()
            .gap(4.0)
            .child(meta_row(
                t!("grid.inspector.row"),
                text(format!("#{}", format_integer(row_number as i64)))
                    .font(t.numeric)
                    .color(t.text_muted),
            ))
            .child(meta_row(
                t!("grid.inspector.state"),
                if value.is_none() {
                    text("NULL".to_string())
                        .font(k.ty.ui_compact.italic())
                        .color(t.text_faint)
                } else {
                    text(t!("grid.inspector.state_value").to_string())
                        .font(k.ty.ui_compact)
                        .color(t.text_muted)
                },
            ))
            .child(meta_row(
                t!("grid.inspector.length"),
                text(length_label).font(t.numeric).color(t.text_muted),
            ))
            .child(meta_row(
                t!("grid.inspector.server_cut"),
                text(
                    if truncated {
                        t!("grid.inspector.yes")
                    } else {
                        t!("grid.inspector.no")
                    }
                    .to_string(),
                )
                .font(k.ty.ui_compact)
                .color(t.text_muted),
            )),
    );

    if truncated {
        body = body.child(
            row()
                .key("inspector-truncated-note")
                .role("note")
                .w_full()
                .px(8.0)
                .py(6.0)
                .radius(t.radius_sm)
                .fill(k.c.warning.bg)
                .border(1.0, k.alpha(k.c.warning.fg, 0.6))
                .child(
                    text(tf!(
                        "grid.inspector.truncated_note",
                        chars = format_integer(DEFAULT_LIMITS.max_cell_chars as i64)
                    ))
                    .font(k.ty.ui_compact)
                    .color(k.c.warning.fg)
                    .wrap(),
                ),
        );
    }

    let copied = grid.inspector_copied();
    let value_header = row()
        .w_full()
        .center_y()
        .justify_between()
        .child(
            text(t!("grid.inspector.value").to_string())
                .font(t.micro)
                .color(t.text_faint),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(
                    text(
                        if copied {
                            t!("grid.inspector.copied")
                        } else {
                            ""
                        }
                        .to_string(),
                    )
                    .font(k.ty.text_xsmall)
                    .color(t.success),
                )
                .child(
                    Button::new(t!("common.action.copy"))
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .icon(if copied {
                            &rune_theme_opencode::icons::CHECK
                        } else {
                            &rune_theme_opencode::icons::COPY
                        })
                        .disabled(value.is_none())
                        .help(if value.is_none() {
                            t!("grid.inspector.copy_null_help")
                        } else {
                            t!("grid.inspector.copy_help")
                        })
                        .on_press(move |s: &mut AppState, tx: &mut Tx| {
                            if s.grid_copy_inspector_value(&copy_owner, tx) {
                                tx.instant();
                            }
                        })
                        .build(k)
                        .key("inspector-copy"),
                ),
        );
    let value_box = col()
        .key("inspector-value-box")
        .w_full()
        .max_h(220.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.bg_base)
        .px(8.0)
        .py(6.0)
        .child(if let Some(value_text) = &value {
            text(value_text.clone())
                .key("inspector-value")
                .font(cell_font(k))
                .color(t.text)
                .wrap()
                .selectable(true)
        } else {
            text("NULL".to_string())
                .key("inspector-value")
                .font(cell_font(k).italic())
                .color(t.text_faint)
                .selectable(true)
        });
    body = body.child(
        col()
            .key("inspector-value-section")
            .w_full()
            .gap(6.0)
            .child(value_header)
            .child(value_box),
    );

    if let Some(json) = grid::pretty_json(value.as_deref()) {
        let json_box = col()
            .key("inspector-json-box")
            .w_full()
            .max_h(260.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .fill(k.c.bg_base)
            .px(8.0)
            .py(6.0)
            .child(
                text(json)
                    .key("inspector-json")
                    .font(TextStyle {
                        size: k.text_size(12.0),
                        line_height: k.text_size(18.0),
                        ..k.ty.mono
                    })
                    .color(t.text_muted)
                    .wrap()
                    .selectable(true),
            );
        body = body.child(
            col()
                .key("inspector-json-section")
                .w_full()
                .gap(6.0)
                .child(text("JSON".to_string()).font(t.micro).color(t.text_faint))
                .child(json_box),
        );
    }

    row().child(handle).child(
        col()
            .key("grid-inspector")
            .w(width)
            .h_full()
            .min_h(0.0)
            .shrink()
            .fill(k.c.layer_01)
            .border_sides([0.0, 0.0, 0.0, 1.0], t.border)
            .child(header)
            .child(body),
    )
}

impl AppState {
    fn grid_column_fit(&mut self, owner: &GridOwner, column_id: &str) {
        let Some(col_index) = column_index_from_id(column_id) else {
            return;
        };
        let width = {
            let Some(grid) = grid_ref(self, owner) else {
                return;
            };
            let Some(meta) = grid.columns().get(col_index).cloned() else {
                return;
            };
            let Some(page) = grid.page() else {
                return;
            };
            page.auto_fit_width(col_index, &meta)
        };
        if let Some(mut grid) = grid_mut(self, owner) {
            grid.grid_mut()
                .set_column_width(column_id.to_string(), width);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::DE;

    #[test]
    fn date_editor_labels_are_german_only_outside_english() {
        assert!(date_labels_in(EN).is_none());
        let labels = date_labels_in(DE).expect("German labels");
        assert_eq!(labels.month_name(3), "März");
        assert_eq!(labels.choose_date_label(), "Datum wählen");
    }
}
