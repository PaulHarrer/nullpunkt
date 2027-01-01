//! SQL tab view (port of `SqlTab.tsx`, `SqlEditor.tsx` and `DangerDialog.tsx`):
//! compact toolbar, rune-kit `CodeEditor` with SQL syntax highlighting and
//! schema-aware completion, resizable editor/results split, statement result
//! tabs over the shared grid, MCP proposal panel and the danger guardrail dialog.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use rune::{
    Cursor, Cx, Drag, El, KeyEvent, LineFill, Phase, ScrollSpec, Side, TextStyle, Tx, col, el,
    memo, row, text,
};
use rune_kit::syntax::{Syntax, SyntaxTheme};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, CodeEditor, ControlSize, Dialog, IconButton,
    IconButtonVariant, IndentStyle, Kit, Menu, MenuItem, PopupItem, PopupList, Select,
    SelectAppearance, SelectOption, Spinner, State,
};
use rune_theme_opencode::icons as ic;

use crate::data::column_id;
use crate::i18n::I18N;
use crate::limits::DEFAULT_LIMITS;
use crate::palette::mod_label;
use crate::result_grid::GridOwner;
use crate::sql::statement_number;
use crate::sql_tab::{MAX_ROW_CHOICES, SqlTabState};
use crate::state::AppState;
use crate::tabs::Tab;
use crate::tokens::{Tokens, format_integer, format_ms};

pub fn view(
    s: &AppState,
    tab: &Tab,
    k: &'static Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let Some(state) = s.sql_tab(&tab.id) else {
        return loading_view(k);
    };
    let t = Tokens::new(k);
    let tab_id = tab.id.clone();
    let mut root = col()
        .key("sql-tab")
        .w_full()
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(k.c.bg_base)
        .child(toolbar(s, state, tab, k, layer));

    if let Some(error) = &state.save_error {
        let id = tab_id.clone();
        root = root.child(
            row()
                .key("sql-save-error-row")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(12.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(row().grow(1.0).shrink().min_w(0.0).child(
                    crate::ui::error_box::error_details(k, error, "sql-save-error"),
                ))
                .child(
                    Button::new(t!("common.action.dismiss"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut AppState| {
                            if let Some(st) = s.sql_tabs.get_mut(&id) {
                                st.save_error = None;
                            }
                        })
                        .build(k)
                        .key("sql-save-error-dismiss"),
                ),
        );
    }

    if let Some(error) = &state.export_error {
        let id = tab_id.clone();
        root = root.child(
            row()
                .key("sql-export-error-row")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(12.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(row().grow(1.0).shrink().min_w(0.0).child(
                    crate::ui::error_box::error_details(k, error, "sql-export-error"),
                ))
                .child(
                    Button::new(t!("common.action.dismiss"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut AppState| {
                            if let Some(st) = s.sql_tabs.get_mut(&id) {
                                st.export_error = None;
                            }
                        })
                        .build(k)
                        .key("sql-export-error-dismiss"),
                ),
        );
    }

    if let Some(notice) = &state.export_notice {
        let id = tab_id.clone();
        root = root.child(
            row()
                .key("sql-export-notice")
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
                    text(if notice.tone == crate::data::ExportTone::Ok {
                        tf!("sql.export.exported", summary = notice.text)
                    } else {
                        notice.text.to_string()
                    })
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
                            if let Some(st) = s.sql_tabs.get_mut(&id) {
                                st.export_notice = None;
                            }
                        })
                        .build(k)
                        .key("sql-export-notice-dismiss"),
                ),
        );
    }

    if s.mcp_ui.enabled() {
        root = root.child(crate::ui::mcp_panel::view(s, &tab_id, k));
    }

    root = root.child(split_area(s, state, &tab_id, k));

    if state.completion.open && !state.completion.items.is_empty() {
        build_completion_popup(state, &tab_id, k, cx, layer);
    }
    root
}

fn loading_view(k: &'static Kit) -> El {
    let t = Tokens::new(k);
    col()
        .key("sql-tab")
        .w_full()
        .h_full()
        .min_h(0.0)
        .center()
        .gap(8.0)
        .fill(k.c.bg_base)
        .child(Spinner::new().size(16.0).color(t.icon_muted).build(k))
        .child(
            text(t!("sql.editor.loading").to_string())
                .font(k.ty.body)
                .color(t.text_muted),
        )
}

fn kbd_chip(label: String, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    row()
        .h(22.0)
        .min_w(22.0)
        .px(5.0)
        .center()
        .radius(t.radius_sm)
        .fill(k.c.layer_02)
        .border(1.0, t.border)
        .child(
            text(label)
                .font(TextStyle {
                    size: k.text_size(11.5),
                    ..k.ty.mono
                })
                .color(t.text_muted),
        )
}

fn kbd_enter_chip(k: &'static Kit) -> El {
    let t = Tokens::new(k);
    row()
        .key("kbd-enter")
        .size(22.0, 22.0)
        .shrink()
        .center()
        .radius(t.radius_sm)
        .fill(k.c.layer_02)
        .border(1.0, t.border)
        .child(
            rune::icon(&ic::ENTER, 13.0)
                .color(t.text_muted)
                .a11y_hidden(),
        )
}

fn sql_syntax_theme(k: &Kit) -> SyntaxTheme {
    let t = Tokens::new(k);
    SyntaxTheme::from_kit(k)
        .with(Syntax::Keyword, t.accent)
        .with(Syntax::String, t.success)
        .with(Syntax::Number, t.warning)
        .with(Syntax::Comment, t.text_faint)
        .with(Syntax::Type, t.text)
        .with(Syntax::Property, t.text_muted)
        .with(Syntax::Variable, t.text)
        .with(Syntax::Operator, t.text_muted)
        .with(Syntax::Punctuation, t.text_muted)
}

fn toolbar(
    s: &AppState,
    state: &SqlTabState,
    tab: &Tab,
    k: &'static Kit,
    layer: &mut Vec<El>,
) -> El {
    let t = Tokens::new(k);
    let tab_id = tab.id.as_str();
    let running = state.running;
    let run_id = tab_id.to_string();
    let cancel_id = tab_id.to_string();
    let run_button = Button::new(t!("common.action.run"))
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Regular)
        .icon(&crate::tokens::PLAY)
        .disabled(running)
        .help(t!("sql.toolbar.run_help"))
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.sql_run(&run_id, tx);
        })
        .build(k)
        .key("sql-run");
    let cancel_button = Button::new(t!("common.action.cancel"))
        .variant(ButtonVariant::Outline)
        .control_size(ControlSize::Regular)
        .icon(&ic::STOP)
        .disabled(!running)
        .help(t!("sql.toolbar.cancel_help"))
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.sql_cancel(&cancel_id, tx);
        })
        .build(k)
        .key("sql-cancel");
    let mut elapsed_row = row()
        .key("sql-elapsed-row")
        .shrink()
        .gap(5.0)
        .center_y()
        .help(if running {
            t!("sql.toolbar.elapsed_running_help")
        } else {
            t!("sql.toolbar.elapsed_last_help")
        });
    if running {
        elapsed_row = elapsed_row.child(
            Spinner::new()
                .size(12.0)
                .color(t.icon_muted)
                .build(k)
                .a11y_hidden(),
        );
    }
    elapsed_row = elapsed_row.child(
        text(state.elapsed_display(running))
            .key("sql-elapsed")
            .font(TextStyle {
                size: k.text_size(13.0),
                line_height: k.text_size(18.0),
                ..k.ty.mono
            })
            .color(if running { t.text } else { t.text_muted }),
    );

    let mod_text = mod_label().to_string();
    let left = row()
        .key("sql-toolbar-left")
        .gap(8.0)
        .center_y()
        .child(
            rune::icon(&ic::TERMINAL, 16.0)
                .color(t.icon_muted)
                .shrink()
                .a11y_hidden(),
        )
        .child(Badge::new("SQL").variant(BadgeVariant::Neutral).build(k))
        .child(run_button)
        .child(
            row()
                .key("sql-run-hint")
                .gap(3.0)
                .center_y()
                .shrink()
                .help(t!("sql.toolbar.run_hint_help"))
                .child(kbd_chip(mod_text, k))
                .child(kbd_enter_chip(k)),
        )
        .child(cancel_button)
        .child(elapsed_row);

    let saved = s
        .linked_query(tab)
        .is_some_and(|query| query.sql == state.edit.text);
    let save_id = tab_id.to_string();
    let save_button = Button::new(if saved {
        t!("sql.toolbar.saved")
    } else {
        t!("common.action.save")
    })
    .variant(ButtonVariant::Outline)
    .control_size(ControlSize::Regular)
    .disabled(saved || state.edit.text.trim().is_empty())
    .help(t!("sql.toolbar.save_help"))
    .on_press(move |s: &mut AppState| s.save_query(&save_id))
    .build(k)
    .key("sql-save");

    // Max rows select.
    let mut row_options = vec![SelectOption::new(
        "default",
        tf!(
            "sql.toolbar.max_rows_default",
            rows = format_integer(DEFAULT_LIMITS.max_rows as i64)
        ),
    )];
    for choice in MAX_ROW_CHOICES {
        row_options.push(SelectOption::new(
            choice.to_string(),
            tf!(
                "sql.toolbar.max_rows_choice",
                rows = format_integer(choice as i64)
            ),
        ));
    }
    let current = state
        .max_rows
        .map(|value| value.to_string())
        .unwrap_or_else(|| "default".to_string());
    let select_id = tab_id.to_string();
    let select_access = tab_id.to_string();
    let max_rows_select = Select::options("sql-max-rows-select", &row_options)
        .label(t!("sql.toolbar.max_rows_a11y"))
        .appearance(SelectAppearance::Field)
        .width(156.0)
        .match_trigger_width()
        .control_size(ControlSize::Regular)
        .current(Some(&current))
        .state(if running {
            State::Disabled
        } else {
            State::Rest
        })
        .open_state(&state.max_rows_select, move |s: &mut AppState| {
            &mut s
                .sql_tabs
                .get_mut(&select_access)
                .expect("sql tab state")
                .max_rows_select
        })
        .on_choose(move |s: &mut AppState, id: &str, _tx: &mut Tx| {
            let choice = if id == "default" {
                None
            } else {
                id.parse::<usize>().ok()
            };
            s.sql_set_max_rows(&select_id, choice);
        })
        .build(k, layer);

    let export_trigger = Button::new(if state.exporting {
        t!("sql.export.button_busy")
    } else {
        t!("sql.export.button")
    })
    .variant(ButtonVariant::Outline)
    .control_size(ControlSize::Regular)
    .icon(&ic::DOWNLOAD)
    .disabled(running || state.exporting)
    .help(t!("sql.export.button_help"))
    .build(k)
    .key("sql-export-button");
    let menu_access = tab_id.to_string();
    let csv_id = tab_id.to_string();
    let json_id = tab_id.to_string();
    let export_menu = Menu::new(format!("sql-export-menu-{tab_id}"))
        .trigger(export_trigger)
        .open_state(&state.export_menu, move |s: &mut AppState| {
            &mut s
                .sql_tabs
                .get_mut(&menu_access)
                .expect("sql tab state")
                .export_menu
        })
        .item(
            MenuItem::new("CSV")
                .key("sql-export-csv")
                .description("export.csv")
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.sql_begin_export(&csv_id, db_core::ExportFormat::Csv, tx);
                    tx.instant();
                }),
        )
        .item(
            MenuItem::new("JSON")
                .key("sql-export-json")
                .description("export.json")
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.sql_begin_export(&json_id, db_core::ExportFormat::Json, tx);
                    tx.instant();
                }),
        )
        .build(k, layer);

    let right = row()
        .key("sql-toolbar-right")
        .shrink()
        .gap(6.0)
        .center_y()
        .child(
            IconButton::new(&ic::BULLET_LIST)
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::Outline)
                .label(t!("sql.toolbar.saved_queries"))
                .help(t!("sql.toolbar.saved_queries"))
                .on_press(|s: &mut AppState| s.open_saved_queries())
                .build(k)
                .key("sql-saved-queries"),
        )
        .child(save_button)
        .child(
            text(t!("sql.toolbar.max_rows").to_string())
                .font(k.ty.text_small)
                .color(t.text_faint)
                .help(t!("sql.toolbar.max_rows_help")),
        )
        .child(
            col()
                .key("sql-max-rows")
                .w(156.0)
                .shrink()
                .child(max_rows_select),
        )
        .child(export_menu);

    row()
        .key("sql-toolbar")
        .w_full()
        .min_h(44.0)
        .flex_wrap()
        .shrink()
        .gap(10.0)
        .center_y()
        .px(12.0)
        .py(6.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(left.grow(1.0))
        .child(right)
}

fn split_area(s: &AppState, state: &SqlTabState, tab_id: &str, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let area_height = state.split_height.max(160.0);
    let editor_height = (state.split_fraction * area_height).clamp(80.0, area_height - 60.0);
    let editor_version = editor_version(state, k, editor_height);
    let editor_key = state.editor_key();
    let editor = memo(editor_key, editor_version, || {
        editor_view(s, state, tab_id, k, editor_height)
    });

    let drag_id = tab_id.to_string();
    let drag_end_id = tab_id.to_string();
    let key_id = tab_id.to_string();
    let handle = row()
        .key("sql-split")
        .w_full()
        .h(6.0)
        .shrink()
        .center_y()
        .justify_center()
        .cursor(Cursor::ResizeNs)
        .focusable(true)
        .role("separator")
        .label(t!("sql.split.label_a11y"))
        .help(t!("sql.split.help"))
        .fill(k.c.layer_01)
        .border_sides([1.0, 0.0, 1.0, 0.0], t.border)
        .on_drag(
            move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| match d.phase {
                Phase::Down => {
                    if let Some(st) = s.sql_tabs.get_mut(&drag_id) {
                        st.split_drag_start = Some(st.split_fraction);
                    }
                }
                Phase::Move => {
                    let (start, height) = match s.sql_tabs.get(&drag_id) {
                        Some(st) => (
                            st.split_drag_start.unwrap_or(st.split_fraction),
                            st.split_height.max(1.0),
                        ),
                        None => return,
                    };
                    s.sql_set_split(&drag_id, start + d.dy / height, false);
                    tx.instant();
                }
                Phase::Up => {
                    let current = s
                        .sql_tabs
                        .get(&drag_end_id)
                        .map(|st| st.split_fraction)
                        .unwrap_or(crate::prefs::SQL_SPLIT_DEFAULT);
                    if let Some(st) = s.sql_tabs.get_mut(&drag_end_id) {
                        st.split_drag_start = None;
                    }
                    s.sql_set_split(&drag_end_id, current, true);
                }
            },
        )
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            s.sql_split_key(&key_id, ev, tx)
        })
        .child(
            el().key("sql-split-grip")
                .w(32.0)
                .h(1.0)
                .fill(t.border_strong)
                .a11y_hidden(),
        );

    let layout_id = tab_id.to_string();
    let results_version = results_version(s, state);
    // A header sort keeps the grid on screen while it runs.
    let results_key = if state.running && state.sorting.is_none() {
        "sql-running"
    } else if state.run_error.is_some() {
        "sql-error"
    } else if state.neutral_message.is_some() {
        "sql-neutral"
    } else if state.outcome.is_some() {
        "sql-results"
    } else {
        "sql-idle-hint"
    };
    let results = memo(results_key, results_version, || {
        results_view(s, state, tab_id, k)
    });

    col()
        .key("sql-split-area")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .on_layout_tx(move |s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
            let height = rect[3];
            let changed = if let Some(st) = s.sql_tabs.get_mut(&layout_id) {
                if height > 0.0 && (st.split_height - height).abs() > 0.5 {
                    st.split_height = height;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if changed {
                tx.instant();
            }
        })
        .child(
            col()
                .key("sql-editor-pane")
                .w_full()
                .h(editor_height)
                .min_h(0.0)
                .min_w(0.0)
                .shrink()
                .fill(k.c.layer_01)
                .child(editor),
        )
        .child(handle)
        .child(
            col()
                .key("sql-results-pane")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .min_w(0.0)
                .fill(k.c.bg_base)
                .child(results),
        )
}

fn hash_value(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn editor_version(state: &SqlTabState, k: &Kit, editor_height: f32) -> u64 {
    let error = state
        .error_position
        .map(|pos| (pos.line, pos.col, pos.offset));
    hash_value(&(
        state.tab_id.as_str(),
        I18N.locale(),
        k.dark,
        editor_height.to_bits(),
        error,
        state.error_offset,
        &state.edit,
    ))
}

fn results_version(s: &AppState, state: &SqlTabState) -> u64 {
    let error = state.run_error.as_ref().map(|error| {
        (
            error.kind.clone(),
            error.message.clone(),
            error.code.clone(),
            error.detail.clone(),
            error.hint.clone(),
            error.position,
        )
    });
    let position = state
        .error_position
        .map(|pos| (pos.line, pos.col, pos.offset));
    let outcome = state.outcome.as_ref().map(|outcome| {
        let results: Vec<u64> = outcome
            .results
            .iter()
            .map(|result| match result {
                crate::sql_tab::SqlResultState::Rows { grid, .. } => {
                    let page = grid.page.as_ref().map(|page| {
                        (
                            page.row_count,
                            page.has_more,
                            page.page_rows(),
                            page.truncated.len(),
                        )
                    });
                    hash_value(&(
                        0u8,
                        result.label(0),
                        page,
                        grid.selection.map(|c| (c.row, c.col)),
                        grid.inspect.map(|c| (c.row, c.col)),
                        grid.copied_until.is_some(),
                        grid.inspector_copied,
                        grid.inspector_width.to_bits(),
                        grid.columns
                            .iter()
                            .map(|column| column.name.clone())
                            .collect::<Vec<_>>(),
                        grid.grid.column_order().to_vec(),
                        (
                            grid.version,
                            grid.sort.as_ref().map(|sort| {
                                sort.iter()
                                    .map(|term| {
                                        (term.column, term.direction == db_core::SortDirection::Asc)
                                    })
                                    .collect::<Vec<_>>()
                            }),
                        ),
                        (0..grid.columns.len())
                            .map(|index| {
                                grid.grid.column_width(&column_id(index)).map(f32::to_bits)
                            })
                            .collect::<Vec<_>>(),
                    ))
                }
                crate::sql_tab::SqlResultState::Command {
                    tag, rows_affected, ..
                } => hash_value(&(1u8, tag.clone(), *rows_affected)),
            })
            .collect();
        (outcome.elapsed_ms.to_bits(), results)
    });
    let prefs = s.grid_prefs.prefs();
    hash_value(&(
        (I18N.locale(), state.run_token),
        state.running,
        // The live timer is not part of the grid shown while sorting.
        state.sorting.is_none().then_some(state.live_ms.to_bits()),
        state.sort_error.as_ref().map(|error| {
            (
                error.message.clone(),
                error.detail.clone(),
                error.hint.clone(),
            )
        }),
        state.active_result,
        state.neutral_message.clone(),
        error,
        position,
        outcome,
        prefs.color_booleans,
        prefs.boolean_toggles,
        prefs.grid_lines,
    ))
}

fn editor_view(
    s: &AppState,
    state: &SqlTabState,
    tab_id: &str,
    k: &'static Kit,
    editor_height: f32,
) -> El {
    let t = Tokens::new(k);
    let edit_id = tab_id.to_string();
    let key_id = tab_id.to_string();
    let change_id = tab_id.to_string();
    let selection_id = tab_id.to_string();
    let editor_key = state.editor_key();
    let mut editor = CodeEditor::new(&state.edit)
        .key(editor_key)
        .language("sql")
        .syntax_theme(sql_syntax_theme(k))
        .style(TextStyle {
            size: k.text_size(14.0),
            line_height: k.text_size(20.0),
            ..k.ty.mono
        })
        .height(editor_height)
        .line_numbers(true)
        .highlight_active_line(true)
        .highlight_matching_brackets(true)
        .auto_close_pairs(true)
        .indent(IndentStyle::Spaces(4))
        .scroll_bar(true)
        .label(t!("sql.editor.label_a11y"))
        .placeholder(tf!("sql.editor.placeholder", modifier = mod_label()))
        .selection_color(k.selection())
        .caret_color(t.accent)
        .on_edit(move |s: &mut AppState| {
            &mut s.sql_tabs.get_mut(&edit_id).expect("sql tab state").edit
        })
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            s.sql_editor_key(&key_id, ev, tx)
        })
        .on_change(move |s: &mut AppState, tx: &mut Tx| {
            s.sql_editor_changed(&change_id, tx);
        })
        .on_input_selection(move |s: &mut AppState, tx: &mut Tx| {
            s.sql_editor_selection_changed(&selection_id, tx);
        });
    if let Some(offset) = state.error_offset
        && state.error_position.is_some()
    {
        let text_value = &state.edit.text;
        let clamped = offset.min(text_value.len());
        let line = state.edit.line_of_byte(clamped);
        let range = state.edit.line_range(line);
        editor = editor.line_fill(
            LineFill::new(range.start, range.end.max(range.start + 1))
                .bg(k.alpha(t.danger, 0.14))
                .left_bar(2.0, t.danger),
        );
    }
    let _ = s;
    editor.build(k).w_full().h_full().min_h(0.0).min_w(0.0)
}

fn results_view(s: &AppState, state: &SqlTabState, tab_id: &str, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    if state.running && state.sorting.is_none() {
        return row()
            .key("sql-running")
            .role("status")
            .w_full()
            .h_full()
            .center()
            .gap(8.0)
            .child(
                Spinner::new()
                    .size(14.0)
                    .color(t.icon_muted)
                    .build(k)
                    .a11y_hidden(),
            )
            .child(
                text(t!("sql.result.running").to_string())
                    .font(k.ty.body)
                    .color(t.text_muted),
            )
            .child(
                text(format!("{} ms", state.live_ms.round() as i64))
                    .key("sql-live-elapsed")
                    .font(t.numeric)
                    .color(t.text_faint),
            );
    }
    if let Some(error) = &state.run_error {
        let mut body = col()
            .key("sql-error")
            .w_full()
            .h_full()
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .padding(8.0)
            .gap(6.0)
            .child(crate::ui::error_box::error_details(
                k,
                error,
                "sql-error-details",
            ));
        if let Some(position) = state.error_position {
            body = body.child(
                row()
                    .key("sql-error-position")
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(tf!(
                            "sql.result.error_position",
                            line = position.line,
                            col = position.col
                        ))
                        .font(TextStyle {
                            size: k.text_size(13.0),
                            line_height: k.text_size(18.0),
                            ..k.ty.mono
                        })
                        .color(t.danger),
                    )
                    .child(
                        text(t!("sql.result.cursor_moved").to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text_faint),
                    ),
            );
        }
        return body;
    }
    if let Some(message) = &state.neutral_message {
        return row()
            .key("sql-neutral")
            .role("status")
            .w_full()
            .min_h(36.0)
            .shrink()
            .gap(8.0)
            .center_y()
            .px(12.0)
            .py(12.0)
            .child(
                rune::icon(&ic::INFO, 14.0)
                    .color(t.icon_faint)
                    .shrink()
                    .a11y_hidden(),
            )
            .child(text(message.clone()).font(k.ty.body).color(t.text_muted));
    }
    let Some(outcome) = &state.outcome else {
        return idle_hint(k);
    };

    let active_index = state.active_result;
    let mut root = col()
        .key("sql-results")
        .w_full()
        .h_full()
        .min_h(0.0)
        .min_w(0.0);

    if outcome.results.len() > 1 {
        let mut tabs = row()
            .key("sql-result-tabs")
            .role("tablist")
            .label(t!("sql.result.tabs_a11y"))
            .w_full()
            .h(28.0)
            .shrink()
            .fill(k.c.layer_01)
            .border_sides([0.0, 0.0, 1.0, 0.0], t.border);
        for (index, result) in outcome.results.iter().enumerate() {
            let active = index == active_index;
            let select_id = tab_id.to_string();
            let label = result.label(index);
            let mut tab_el = row()
                .key(format!("sql-result-tab-{index}"))
                .role("tab")
                .label(label.clone())
                .focusable(true)
                .cursor(Cursor::Pointer)
                .h_full()
                .px(10.0)
                .center_y()
                .shrink()
                .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
                .fill(if active { k.c.bg_base } else { k.c.layer_01 })
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    s.sql_select_result(&select_id, index, tx);
                })
                .child(
                    text(label)
                        .font(TextStyle {
                            size: k.text_size(13.0),
                            line_height: k.text_size(18.0),
                            ..k.ty.mono
                        })
                        .color(if active { t.text } else { t.text_muted }),
                );
            if active {
                tab_el = tab_el.child(
                    el().pin(None, None, Some(0.0), Some(0.0))
                        .h(1.0)
                        .fill(t.accent)
                        .a11y_hidden(),
                );
            }
            tabs = tabs.child(tab_el);
        }
        root = root.child(tabs);
    }

    if let Some(error) = &state.sort_error {
        let id = tab_id.to_string();
        root = root.child(
            row()
                .key("sql-sort-error-row")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(12.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(row().grow(1.0).shrink().min_w(0.0).child(
                    crate::ui::error_box::error_details(k, error, "sql-sort-error"),
                ))
                .child(
                    Button::new(t!("common.action.dismiss"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut AppState| {
                            if let Some(st) = s.sql_tabs.get_mut(&id) {
                                st.sort_error = None;
                            }
                        })
                        .build(k)
                        .key("sql-sort-error-dismiss"),
                ),
        );
    }

    let content = match outcome.results.get(active_index) {
        None => row()
            .key("sql-no-results")
            .w_full()
            .grow(1.0)
            .center()
            .padding(24.0)
            .child(
                text(t!("sql.result.no_results").to_string())
                    .font(k.ty.body)
                    .color(t.text_muted),
            ),
        Some(crate::sql_tab::SqlResultState::Rows { grid, .. }) => {
            let owner = GridOwner::SqlResult {
                tab_id: tab_id.to_string(),
                result_index: active_index,
            };
            let mut row_el = row()
                .key("sql-result-grid-row")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .min_w(0.0)
                .child(crate::ui::result_grid::grid_view(
                    s,
                    owner.clone(),
                    k,
                    grid.sort.is_some(),
                ));
            if grid.inspect.is_some() {
                row_el = row_el.child(crate::ui::result_grid::inspector(s, &owner, k));
            }
            row_el
        }
        Some(crate::sql_tab::SqlResultState::Command {
            tag, rows_affected, ..
        }) => row()
            .key("sql-command-result")
            .w_full()
            .grow(1.0)
            .center()
            .padding(24.0)
            .child(
                col()
                    .items_center()
                    .gap(4.0)
                    .child(
                        text(tag.clone())
                            .font(TextStyle {
                                size: k.text_size(14.0),
                                line_height: k.text_size(20.0),
                                ..k.ty.mono
                            })
                            .color(t.text),
                    )
                    .child(
                        text(match rows_affected {
                            Some(rows) => tn!(
                                "sql.result.rows_affected",
                                *rows,
                                rows = format_integer(*rows as i64)
                            ),
                            None => t!("sql.result.command_completed").to_string(),
                        })
                        .font(k.ty.body)
                        .color(t.text_muted),
                    ),
            ),
    };
    root = root.child(content);

    // Result footer strip (backend elapsed + row counts).
    let active = outcome.results.get(active_index);
    let rows_text = match active {
        None => t!("sql.result.strip_rows_none").to_string(),
        Some(crate::sql_tab::SqlResultState::Rows { grid, .. }) => match grid.page.as_ref() {
            Some(page) => tf!(
                "sql.result.strip_rows",
                rows = format!(
                    "{}{}",
                    format_integer(page.row_count as i64),
                    if page.has_more { "+" } else { "" }
                )
            ),
            None => t!("sql.result.strip_rows_none").to_string(),
        },
        Some(crate::sql_tab::SqlResultState::Command { rows_affected, .. }) => {
            match rows_affected {
                Some(rows) => tf!(
                    "sql.result.strip_affected",
                    rows = format_integer(*rows as i64)
                ),
                None => t!("sql.result.strip_affected_none").to_string(),
            }
        }
    };
    let mut strip = row()
        .key("sql-result-strip")
        .w_full()
        .h(24.0)
        .shrink()
        .gap(12.0)
        .center_y()
        .px(8.0)
        .fill(k.c.layer_01)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(
            text(tf!(
                "sql.result.elapsed",
                time = format_ms(Some(outcome.elapsed_ms))
            ))
            .key("sql-result-elapsed")
            .font(TextStyle {
                size: k.text_size(12.0),
                line_height: k.text_size(16.0),
                ..k.ty.mono
            })
            .color(t.text_muted)
            .help(t!("sql.result.elapsed_help")),
        )
        .child(
            text(rows_text)
                .key("sql-result-rows")
                .font(t.numeric)
                .color(t.text_muted)
                .help(t!("sql.result.rows_help")),
        );
    if let Some(crate::sql_tab::SqlResultState::Rows { grid, .. }) = active
        && let Some(page) = grid.page.as_ref()
    {
        if page.has_more {
            strip = strip.child(
                text(tn!(
                    "sql.result.truncated_at",
                    page.row_count,
                    rows = format_integer(page.row_count as i64)
                ))
                .key("sql-result-truncated")
                .font(t.numeric)
                .color(t.warning)
                .help(tn!(
                    "sql.result.truncated_at_help",
                    page.row_count,
                    rows = format_integer(page.row_count as i64)
                )),
            );
        }
        if !page.truncated.is_empty() {
            strip = strip.child(
                text(tn!(
                    "sql.result.cells_truncated",
                    page.truncated.len(),
                    cells = format_integer(page.truncated.len() as i64)
                ))
                .key("sql-result-cells-truncated")
                .font(t.numeric)
                .color(t.text_faint)
                .help(t!("sql.result.cells_truncated_help")),
            );
        }
    }
    strip = strip.child(el().grow(1.0)).child(
        text(tn!("sql.result.statement_count", outcome.results.len()))
            .key("sql-result-count")
            .font(t.numeric)
            .color(t.text_muted),
    );
    root = root.child(strip);
    root
}

fn idle_hint(k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mod_text = mod_label().to_string();
    let mut intro = row()
        .gap(4.0)
        .center_y()
        .child(
            text(t!("sql.idle.intro_before").to_string())
                .font(k.ty.body)
                .color(t.text_muted),
        )
        .child(kbd_chip(mod_text, k))
        .child(kbd_enter_chip(k));
    // Empty in languages whose sentence ends with the keys.
    let after = t!("sql.idle.intro_after");
    if !after.is_empty() {
        intro = intro.child(text(after.to_string()).font(k.ty.body).color(t.text_muted));
    }
    col()
        .key("sql-idle-hint")
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .padding(24.0)
        .child(rune::icon(&ic::TERMINAL, 20.0).color(t.icon_faint))
        .child(intro)
        .child(
            text(t!("sql.idle.help").to_string())
                .font(k.ty.ui_compact)
                .color(t.text_faint)
                .wrap()
                .max_w(460.0),
        )
}

/// Completion list directly below the caret line (above it when there is no room).
fn build_completion_popup(
    state: &SqlTabState,
    tab_id: &str,
    k: &'static Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) {
    let editor_key = state.editor_key();
    // Without a visible caret (editor unfocused, or the caret line scrolled out
    // of the editor) there is nothing to attach the list to.
    let (Some(caret), Some(editor)) = (cx.caret(&editor_key), cx.window_layout(&editor_key)) else {
        return;
    };
    let caret_middle = caret[1] + caret[3] / 2.0;
    if caret_middle < editor[1] || caret_middle > editor[1] + editor[3] {
        return;
    }
    let items: Vec<PopupItem> = state
        .completion
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            PopupItem::new(item.clone(), item.clone())
                .selected(Some(index) == Some(state.completion.active))
        })
        .collect();
    let active_id = tab_id.to_string();
    let choose_id = tab_id.to_string();
    PopupList::<AppState>::new(format!("sql-completion-{tab_id}"), editor_key)
        .anchored_rect(caret, Side::Bottom, rune::Align::Start, 4.0)
        .open(true)
        .label(t!("sql.editor.completions_a11y"))
        .items(items)
        .active(Some(
            state
                .completion
                .active
                .min(state.completion.items.len().saturating_sub(1)),
        ))
        .width(320.0)
        .max_height(220.0)
        .padding(4.0)
        .on_active_tx(move |s: &mut AppState, index: usize, tx: &mut Tx| {
            if let Some(st) = s.sql_tabs.get_mut(&active_id) {
                st.completion.active = index;
                tx.instant();
            }
        })
        .on_choose(move |s: &mut AppState, id: &str, tx: &mut Tx| {
            s.sql_completion_accept(&choose_id, Some(id), tx);
        })
        .build(k, layer);
}

// ---------------------------------------------------------------------------
// Danger confirmation dialog
// ---------------------------------------------------------------------------

pub fn build_danger_dialog(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let Some((_tab_id, pending)) = s.sql_pending_danger() else {
        return;
    };
    let mut body = col().key("sql-danger-body").w_full().gap(8.0).child(
        row()
            .w_full()
            .gap(8.0)
            .items_start()
            .child(
                rune::icon(&ic::WARNING, 16.0)
                    .color(t.danger)
                    .shrink()
                    .a11y_hidden(),
            )
            .child(
                text(t!("sql.danger.intro").to_string())
                    .font(k.ty.body)
                    .color(t.text)
                    .wrap()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            ),
    );
    if !pending.dangers.is_empty() {
        let mut list = col().key("sql-danger-list").w_full().gap(6.0);
        for (index, danger) in pending.dangers.iter().enumerate() {
            let mut snippet_box = col()
                .key("sql-danger-snippet")
                .w_full()
                .max_h(120.0)
                .min_h(0.0)
                .shrink()
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .radius(t.radius_sm)
                .border(1.0, t.border)
                .fill(k.c.bg_base)
                .px(8.0)
                .py(5.0)
                .child(
                    text(danger.snippet.clone())
                        .font(TextStyle {
                            size: k.text_size(13.0),
                            line_height: k.text_size(19.0),
                            ..k.ty.mono
                        })
                        .color(t.text)
                        .wrap()
                        .selectable(true),
                );
            if danger.snippet.is_empty() {
                snippet_box = snippet_box.child(
                    text(t!("sql.danger.empty_statement").to_string())
                        .font(k.ty.ui_compact)
                        .color(t.text_faint),
                );
            }
            list = list.child(
                col()
                    .key(format!("sql-danger-item-{index}"))
                    .w_full()
                    .gap(5.0)
                    .radius(t.radius_sm)
                    .border(1.0, k.alpha(k.c.danger.fg, 0.5))
                    .fill(k.c.danger.bg)
                    .px(8.0)
                    .py(6.0)
                    .child(
                        row()
                            .w_full()
                            .gap(6.0)
                            .center_y()
                            .child(
                                Badge::new(crate::sql::danger_kind_label(danger.kind))
                                    .variant(BadgeVariant::Danger)
                                    .build(k),
                            )
                            .child(
                                text(tf!(
                                    "sql.danger.statement_number",
                                    number = statement_number(danger.statement_index)
                                ))
                                .font(TextStyle {
                                    size: k.text_size(13.0),
                                    line_height: k.text_size(18.0),
                                    ..k.ty.mono
                                })
                                .color(t.text_muted),
                            ),
                    )
                    .child(snippet_box),
            );
        }
        body = body.child(list);
    }
    let footer = row()
        .key("sql-danger-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Large)
                .help(t!("sql.danger.cancel_help"))
                .on_press(|s: &mut AppState, tx: &mut Tx| s.sql_danger_cancel(tx))
                .build(k)
                .key("sql-danger-cancel"),
        )
        .child(
            Button::new(t!("sql.danger.confirm"))
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Large)
                .icon(&ic::WARNING)
                .help(t!("sql.danger.confirm_help"))
                .on_press(|s: &mut AppState, tx: &mut Tx| s.sql_danger_confirm(tx))
                .build(k)
                .key("sql-danger-confirm"),
        );
    Dialog::new("sql-danger", t!("sql.danger.title"))
        .description(t!("sql.danger.description"))
        .open(true)
        .width(540.0)
        .fit()
        .body_padded(true)
        .body_scrollable(true)
        .click_outside(false)
        .on_close_tx(|s: &mut AppState, tx: &mut Tx| s.sql_danger_cancel(tx))
        .child(body)
        .footer(footer)
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_tab::ResultKeys;

    #[test]
    fn results_version_changes_with_keys_and_column_widths() {
        let mut s = crate::test_support::demo_sql_state("SELECT * FROM orders;");
        let tab_id = s.sql_tabs.keys().next().expect("sql tab").clone();
        let version = |s: &AppState| results_version(s, &s.sql_tabs[&tab_id]);
        let before = version(&s);

        let grid = s
            .sql_tabs
            .get_mut(&tab_id)
            .and_then(|state| state.result_grid_mut(0))
            .expect("rows result");
        grid.apply_keys(ResultKeys {
            columns: vec![None; grid.columns.len()],
            sources: vec![None; grid.columns.len()],
            unique_key: Vec::new(),
        });
        let after_keys = version(&s);
        assert_ne!(before, after_keys);

        s.sql_tabs
            .get_mut(&tab_id)
            .and_then(|state| state.result_grid_mut(0))
            .expect("rows result")
            .grid
            .set_column_width("c0", 222.0);
        assert_ne!(after_keys, version(&s));
    }
}
