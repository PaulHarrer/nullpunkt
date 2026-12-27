//! Data tab view (port of `DataTab.tsx`): toolbar (filter, paging, refresh,
//! export) and the shared virtualized result grid + cell inspector.

use db_core::ExportFormat;
use rune::{El, Key, KeyEvent, TextStyle, Tx, col, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    Menu, MenuItem, Select, SelectAppearance, SelectOption, Spinner,
};
use rune_theme_opencode::icons as ic;

use crate::data::DataTabState;
use crate::state::AppState;
use crate::tabs::Tab;
use crate::tokens::{Tokens, format_compact, format_integer};
use crate::ui::error_box::error_details;

const EXPORT_MENU_KEY: &str = "data-export";

fn cell_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(12.5),
        line_height: k.text_size(16.0),
        ..k.ty.mono
    }
}

pub fn view(s: &AppState, tab: &Tab, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let Some(st) = s.data_tab(&tab.id) else {
        return loading_view(k);
    };
    let mut root = col()
        .key("data-tab")
        .w_full()
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .child(toolbar(s, tab, st, k, layer));

    if let Some(error) = &st.error {
        root = root.child(
            row()
                .key("data-error-row")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(12.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], Tokens::new(k).border)
                .child(
                    row()
                        .w_full()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(error_details(k, error, "data-error")),
                )
                .child(
                    Button::new(t!("common.action.retry"))
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .disabled(st.loading)
                        .on_press({
                            let tab_id = tab.id.clone();
                            move |s: &mut AppState| s.data_refresh(&tab_id)
                        })
                        .build(k)
                        .key("data-retry"),
                ),
        );
    }

    if let Some(error) = &st.export_error {
        let tab_id = tab.id.clone();
        root = root.child(
            row()
                .key("data-export-error-row")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(12.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], Tokens::new(k).border)
                .child(row().grow(1.0).shrink().min_w(0.0).child(error_details(
                    k,
                    error,
                    "data-export-error",
                )))
                .child(
                    Button::new(t!("common.action.dismiss"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut AppState| {
                            if let Some(st) = s.data_tabs.get_mut(&tab_id) {
                                st.export_error = None;
                            }
                        })
                        .build(k)
                        .key("data-export-error-dismiss"),
                ),
        );
    }

    if let Some(error) = &st.cell_edit_error {
        let tab_id = tab.id.clone();
        root = root.child(
            row()
                .key("data-cell-edit-error-row")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(12.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], Tokens::new(k).border)
                .child(row().grow(1.0).shrink().min_w(0.0).child(error_details(
                    k,
                    error,
                    "data-cell-edit-error",
                )))
                .child(
                    Button::new(t!("common.action.dismiss"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut AppState| {
                            if let Some(st) = s.data_tabs.get_mut(&tab_id) {
                                st.cell_edit_error = None;
                            }
                        })
                        .build(k)
                        .key("data-cell-edit-error-dismiss"),
                ),
        );
    }

    if let Some(notice) = &st.export_notice {
        let t = Tokens::new(k);
        let tab_id = tab.id.clone();
        root = root.child(
            row()
                .key("data-export-notice")
                .role("status")
                .w_full()
                .shrink()
                .gap(8.0)
                .center_y()
                .px(12.0)
                .py(5.0)
                .fill(k.c.layer_01)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(
                    text(notice.text.clone())
                        .font(k.ty.ui_compact)
                        .color(t.text_muted)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    Button::new(t!("common.action.dismiss"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut AppState| {
                            if let Some(st) = s.data_tabs.get_mut(&tab_id) {
                                st.export_notice = None;
                            }
                        })
                        .build(k)
                        .key("data-export-notice-dismiss"),
                ),
        );
    }

    let mut area = row()
        .key("data-grid-area")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(k.c.bg_base)
        .child(crate::ui::result_grid::grid_view(
            s,
            crate::result_grid::GridOwner::Data(tab.id.clone()),
            k,
            true,
        ));
    if st.inspect.is_some() {
        area = area.child(crate::ui::result_grid::inspector(
            s,
            &crate::result_grid::GridOwner::Data(tab.id.clone()),
            k,
        ));
    }
    root = root.child(area);

    // Clicking anywhere outside the open inline editor commits it (even on
    // targets that do not take keyboard focus, such as a column header).
    let observe_tab = tab.id.clone();
    root = root.on_any_press(
        move |s: &mut AppState, _btn: rune::PointerButton, p: rune::PointerEvent, tx: &mut Tx| {
            let Some(state) = s.data_tabs.get(&observe_tab) else {
                return;
            };
            if state.editing_picker_open() {
                return;
            }
            let Some(editor) = state.editing.as_ref() else {
                return;
            };
            let expected_key = crate::data::cell_editor_key(editor.row, editor.col);
            let x = p.window_x;
            let y = p.window_y;
            let tab_id = observe_tab.clone();
            tx.elements_at(x, y, move |s: &mut AppState, stack, tx: &mut Tx| {
                let inside = stack.iter().any(|picked| {
                    picked.path().contains(&expected_key)
                        || picked.key().is_some_and(|key| key.contains(&expected_key))
                });
                if inside {
                    return;
                }
                let still_same_editor = s
                    .data_tabs
                    .get(&tab_id)
                    .and_then(|state| state.editing.as_ref())
                    .is_some_and(|editor| {
                        crate::data::cell_editor_key(editor.row, editor.col) == expected_key
                    });
                if still_same_editor {
                    s.data_commit_edit(&tab_id);
                    tx.instant();
                }
            });
        },
    );
    root
}

fn loading_view(k: &'static Kit) -> El {
    let t = Tokens::new(k);
    col()
        .key("data-tab")
        .w_full()
        .h_full()
        .min_h(0.0)
        .center()
        .gap(8.0)
        .fill(k.c.bg_base)
        .child(Spinner::new().size(16.0).color(t.icon_muted).build(k))
        .child(
            text(t!("grid.loading_rows").to_string())
                .font(k.ty.body)
                .color(t.text_muted),
        )
}

fn toolbar(s: &AppState, tab: &Tab, st: &DataTabState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let tab_id = tab.id.clone();
    let table = tab.table.as_ref();
    let icon = table
        .and_then(|table| {
            s.explorer
                .tables
                .iter()
                .find(|entry| entry.schema == table.schema && entry.name == table.name)
        })
        .map(|info| crate::tokens::table_kind_icon(info.kind))
        .unwrap_or(&crate::tokens::TABLE);
    let table_name = table
        .map(|table| format!("{}.{}", table.schema, table.name))
        .unwrap_or_else(|| tab.title.clone());

    let filter_id = tab_id.clone();
    let filter_edit_id = tab_id.clone();
    let filter = rune_kit::TextInput::new(&st.filter)
        .label(t!("grid.data.filter_a11y"))
        .placeholder(t!("grid.data.filter_placeholder"))
        .leading_icon(&ic::MAGNIFYING_GLASS)
        .width(Some(300.0))
        .height(30.0)
        .text_style(cell_font(k))
        .clear_button()
        .clear_button_label(t!("grid.data.filter_clear_a11y"))
        .on_edit(move |s: &mut AppState| {
            &mut s
                .data_tabs
                .get_mut(&filter_edit_id)
                .expect("active data tab state")
                .filter
        })
        .on_change(move |s: &mut AppState, tx: &mut Tx| {
            s.data_filter_changed(&filter_id, tx);
        })
        .on_action({
            let tab_id = tab_id.clone();
            move |s: &mut AppState, tx: &mut Tx| {
                s.data_filter_clear(&tab_id, tx);
                tx.instant();
            }
        })
        .on_key_preview({
            let tab_id = tab_id.clone();
            move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| match ev.key {
                Key::Enter => {
                    s.data_filter_apply_now(&tab_id);
                    tx.instant();
                    true
                }
                Key::Escape => {
                    let has_text = s
                        .data_tabs
                        .get(&tab_id)
                        .is_some_and(|state| !state.filter.text.is_empty());
                    if has_text {
                        s.data_filter_clear(&tab_id, tx);
                        tx.instant();
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        })
        .build(k)
        .key("data-filter")
        // Gives way well before the table name does.
        .shrink_by(20.0)
        .min_w(100.0);

    let mut left = row()
        .key("data-toolbar-left")
        .gap(10.0)
        .center_y()
        .child(rune::icon(icon, 16.0).color(t.icon_muted).a11y_hidden())
        .child(
            Badge::new(t!("grid.data.badge"))
                .variant(BadgeVariant::Neutral)
                .build(k),
        )
        .child(
            text(table_name)
                .key("data-table-name")
                .font(TextStyle {
                    size: k.text_size(13.0),
                    line_height: k.text_size(18.0),
                    ..k.ty.mono
                })
                .color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0)
                .max_w(240.0),
        )
        .child(filter);

    if st.loading || st.loading_more {
        left = left.child(
            Spinner::new()
                .size(14.0)
                .color(t.icon_muted)
                .build(k)
                .key("data-loading"),
        );
    }

    let can_prev =
        st.page.as_ref().is_some_and(|page| page.offset > 0) && !st.loading && !st.loading_more;
    let can_next = st
        .page
        .as_ref()
        .is_some_and(|page| page.has_more && page.page_rows() > 0)
        && !st.loading
        && !st.loading_more;
    let range_label = st.range_label();
    let choices = st.page_size_choices();
    let options: Vec<SelectOption> = choices
        .iter()
        .map(|&size| {
            SelectOption::new(
                size.to_string(),
                tf!(
                    "grid.data.page_size_option",
                    rows = format_integer(size as i64)
                ),
            )
        })
        .collect();
    let page_select_id = tab_id.clone();
    let page_select_access_id = tab_id.clone();
    let page_select = Select::options("data-page-size-select", &options)
        .label(t!("grid.data.page_size_a11y"))
        .appearance(SelectAppearance::Field)
        .width(122.0)
        .match_trigger_width()
        .control_size(ControlSize::Regular)
        .current(Some(&st.page_size.to_string()))
        .open_state(&st.page_size_select, move |s: &mut AppState| {
            &mut s
                .data_tabs
                .get_mut(&page_select_access_id)
                .expect("active data tab state")
                .page_size_select
        })
        .on_choose(move |s: &mut AppState, id: &str, _tx: &mut Tx| {
            if let Ok(size) = id.parse::<u32>() {
                s.data_set_page_size(&page_select_id, size);
            }
        })
        .build(k, layer);

    let export_trigger = Button::new(if st.exporting {
        t!("grid.export.busy")
    } else {
        t!("grid.export.button")
    })
    .variant(ButtonVariant::Outline)
    .control_size(ControlSize::Regular)
    .icon(&ic::DOWNLOAD)
    .disabled(st.exporting)
    .help(t!("grid.export.button_help"))
    .build(k)
    .key("data-export-button");

    let menu_access_id = tab_id.clone();
    let csv_id = tab_id.clone();
    let json_id = tab_id.clone();
    let menu_key = format!("{EXPORT_MENU_KEY}-{}", tab.id);
    let export_menu = Menu::new(menu_key)
        .trigger(export_trigger)
        .open_state(&st.export_menu, move |s: &mut AppState| {
            &mut s
                .data_tabs
                .get_mut(&menu_access_id)
                .expect("active data tab state")
                .export_menu
        })
        .item(
            MenuItem::new("CSV")
                .key("data-export-csv")
                .description("export.csv")
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.data_begin_export(&csv_id, ExportFormat::Csv, tx);
                    tx.instant();
                }),
        )
        .item(
            MenuItem::new("JSON")
                .key("data-export-json")
                .description("export.json")
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.data_begin_export(&json_id, ExportFormat::Json, tx);
                    tx.instant();
                }),
        )
        .build(k, layer);

    let prev_id = tab_id.clone();
    let next_id = tab_id.clone();
    let refresh_id = tab_id.clone();
    let open_query_id = tab_id.clone();
    let mut info = row()
        .key("data-toolbar-info")
        .gap(6.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .clip_rounded(0.0)
        .child(
            text(range_label)
                .key("data-range-label")
                .font(t.numeric)
                .color(if st.loading || st.loading_more {
                    t.text_faint
                } else {
                    t.text_muted
                })
                .help(if st.page.as_ref().is_some_and(|page| page.has_more) {
                    if s.grid_prefs.prefs().auto_paginate {
                        t!("grid.data.range_scroll_help")
                    } else {
                        t!("grid.data.range_more_help")
                    }
                } else {
                    t!("grid.data.range_help")
                })
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if let Some(rows) = tab.row_count {
        let session_kind = s
            .conn
            .session(st.session_id)
            .map(|session| session.kind)
            .unwrap_or(db_core::DbKind::Postgres);
        info = info.child(
            text(tf!("grid.row_estimate", rows = format_compact(Some(rows))))
                .key("data-row-estimate")
                .font(t.numeric)
                .color(t.text_faint)
                .help(crate::ui::row_estimate_help(session_kind))
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }
    let right = row()
        .key("data-toolbar-right")
        .gap(6.0)
        .center_y()
        .child(
            IconButton::new(&ic::CHEVRON_LEFT)
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::Outline)
                .label(t!("grid.data.previous_page"))
                .help(t!("grid.data.previous_page"))
                .disabled(!can_prev)
                .on_press(move |s: &mut AppState| s.data_prev_page(&prev_id))
                .build(k)
                .key("data-prev-page"),
        )
        .child(
            IconButton::new(&ic::CHEVRON_RIGHT)
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::Outline)
                .label(t!("grid.data.next_page"))
                .help(if can_next {
                    t!("grid.data.next_page")
                } else {
                    t!("grid.data.no_more_rows")
                })
                .disabled(!can_next)
                .on_press(move |s: &mut AppState| s.data_next_page(&next_id))
                .build(k)
                .key("data-next-page"),
        )
        .child(col().key("data-page-size").w(122.0).child(page_select))
        .child(
            IconButton::new(&ic::REFRESH)
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::Outline)
                .label(t!("grid.data.refresh_a11y"))
                .help(t!("grid.data.refresh_help"))
                .disabled(st.loading || st.loading_more)
                .on_press(move |s: &mut AppState| s.data_refresh(&refresh_id))
                .build(k)
                .key("data-refresh"),
        )
        .child(
            IconButton::new(&ic::TERMINAL)
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::Outline)
                .label(t!("grid.data.open_query"))
                .help(t!("grid.data.open_query"))
                .disabled(!st.can_open_query())
                .on_press(move |s: &mut AppState| {
                    s.data_open_query(&open_query_id);
                })
                .build(k)
                .key("data-open-query"),
        )
        .child(export_menu);

    row()
        .key("data-toolbar")
        .w_full()
        .h(44.0)
        .shrink()
        .gap(6.0)
        .center_y()
        .px(12.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        // The left group takes the leftover space; the info group gives way first.
        .child(left.grow(1.0).min_w(200.0).mr(4.0))
        .child(info)
        .child(right)
}
