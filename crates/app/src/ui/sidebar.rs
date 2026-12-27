//! Left sidebar in the dark window chrome (port of
//! `src/components/layout/Sidebar.tsx`, `src/components/explorer/*` and
//! `src/stores/explorerStore.ts`).
//!
//! Top to bottom: the connection selector (switch / disconnect / manage, so
//! saved profiles that are not connected stay reachable), then one collapsible
//! section per open session in connect order. Each section has its own header
//! (status dot, database logo, name, actions menu), schema selector, table filter
//! and virtualised table list. Focusing any part of a section activates that
//! session; Enter opens Data, Shift+Enter opens Structure, double-click opens
//! Data, arrows navigate within and across sections, `/` focuses the filter
//! and F5 refreshes.

use std::borrow::Cow;

use app_core::dto::SessionInfo;
use db_core::{SchemaInfo, TableInfo, TableRef};
use rune::{
    Align, Color, Cursor, El, GrowthSpec, Key, KeyEvent, ScrollFade, ScrollSpec, Tx, col, el, icon,
    rich, row, text,
};
use rune_kit::shell::Sidebar;
use rune_kit::{
    Badge, BadgeVariant, Checkbox, ControlSize, IconButton, IconButtonVariant, Kit, Menu, MenuItem,
    Select, SelectAppearance, SelectOption, Spinner, TextInput,
};
use rune_theme_opencode::icons as ic;
use uuid::Uuid;

use crate::manager::db_kind_label;
use crate::prefs::{SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH};
use crate::state::{AppState, TableMenu};
use crate::tabs::TabKind;
use crate::tokens::{
    PANEL_INSET, RESIZE_STRIP_WIDTH, SIDEBAR_ROW_HEIGHT, Tokens, db_kind_icon, format_bytes,
    format_compact, table_kind_icon, table_kind_label,
};
use crate::ui::{KIND_LOGO_SIZE, kind_logo, system_schema_label};

const SIDEBAR_STEP: f32 = 16.0;
/// Width of the fade on table list edges that hide more rows: one row.
const LIST_EDGE_FADE: f32 = SIDEBAR_ROW_HEIGHT;

/// Header row element key for a session section.
pub fn session_header_key(session_id: Uuid) -> String {
    format!("session-header-{session_id}")
}

/// Table row element key for a table in a session's section (unique per
/// session so two open sessions can show the same `schema.table`).
pub fn row_key_for(session_id: Uuid, schema: &str, name: &str) -> String {
    format!("table-{session_id}-{schema}.{name}")
}

/// Table filter input key for a session's section.
pub fn table_filter_key(session_id: Uuid) -> String {
    format!("table-filter-{session_id}")
}

fn schema_select_key(session_id: Uuid) -> String {
    format!("schema-select-{session_id}")
}

fn refresh_key(session_id: Uuid) -> String {
    format!("refresh-schema-{session_id}")
}

fn include_system_key(session_id: Uuid) -> String {
    format!("include-system-{session_id}")
}

fn table_list_key(session_id: Uuid) -> String {
    format!("table-list-{session_id}")
}

fn table_virtual_key(session_id: Uuid) -> String {
    format!("table-virtual-{session_id}")
}

fn session_section_key(session_id: Uuid) -> String {
    format!("session-section-{session_id}")
}

fn virtual_row(s: &AppState, session_id: Uuid, index: usize) -> Option<&TableInfo> {
    let explorer = s.explorer(session_id)?;
    let visible = explorer.visible_rows();
    let row_index = *visible.get(index)?;
    explorer.tables.get(row_index)
}

pub fn view(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let width = s.prefs.sidebar_width;
    let mut sb = Sidebar::new()
        .label(t!("shell.sidebar.connections_a11y"))
        .inset(PANEL_INSET)
        .header_gap(6.0)
        .header_padding(6.0, 6.0)
        .row_height(SIDEBAR_ROW_HEIGHT)
        .header(header(s, k, layer));

    if s.conn.sessions.is_empty() {
        sb = sb.body(message_body(
            k,
            t!("shell.sidebar.not_connected"),
            Some(t!("shell.sidebar.not_connected_help")),
        ));
    } else {
        sb = sb.body(sessions_body(s, k, layer));
    }
    table_menu(s, k, layer);

    let content = sb.build(k);
    col()
        .key("sidebar-pane")
        .w(width)
        .h_full()
        .min_h(0.0)
        .shrink()
        .fill(t.chrome)
        .child(content)
}

/// Mount the open right-click menu of a table row.
fn table_menu(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let Some(menu) = &s.table_menu else {
        return;
    };
    let name = menu.name.clone();
    let qualified = format!("{}.{}", menu.schema, menu.name);
    let copy = |label: &str, key: &str, value: String| {
        MenuItem::new(label.to_string())
            .key(key.to_string())
            .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                tx.copy(value.clone());
                s.table_menu = None;
                tx.instant();
            })
    };
    Menu::new("table-row-menu")
        .label(t!("shell.table_menu.label_a11y"))
        .open(true)
        .at(menu.point.x, menu.point.y)
        .focus_return(row_key_for(menu.session_id, &menu.schema, &menu.name))
        .item(copy(
            t!("shell.table_menu.copy_name"),
            "table-copy-name",
            name,
        ))
        .item(copy(
            t!("shell.table_menu.copy_qualified_name"),
            "table-copy-qualified-name",
            qualified,
        ))
        .on_close(|s: &mut AppState| s.table_menu = None)
        .build_overlay(k, layer);
}

fn sessions_body(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let mut list = col().key("sidebar-sessions").w_full().grow(1.0).min_h(0.0);
    // An expanded section fills the sidebar, so the last section then sits
    // directly on the status bar's own top line and must not add a second one.
    let fills_sidebar = s.conn.sessions.iter().any(|session| {
        s.explorer(session.session_id)
            .is_some_and(|explorer| explorer.expanded)
    });
    let last = s.conn.sessions.len().saturating_sub(1);
    for (i, session) in s.conn.sessions.iter().enumerate() {
        let bottom_line = !(fills_sidebar && i == last);
        list = list.child(session_section(s, session, bottom_line, k, layer));
    }
    list
}

fn session_section(
    s: &AppState,
    session: &SessionInfo,
    bottom_line: bool,
    k: &'static Kit,
    layer: &mut Vec<El>,
) -> El {
    let t = Tokens::new(k);
    let session_id = session.session_id;
    let Some(explorer) = s.explorer(session_id) else {
        return el().key(session_section_key(session_id));
    };
    let active = s.conn.active_session == Some(session_id);
    let expanded = explorer.expanded;
    let mut section = col()
        .key(session_section_key(session_id))
        .w_full()
        .border_sides(
            [0.0, 0.0, if bottom_line { 1.0 } else { 0.0 }, 0.0],
            t.border,
        )
        .on_focus_within_change(move |s: &mut AppState, within, tx: &mut Tx| {
            if within
                && s.conn.session(session_id).is_some()
                && s.conn.active_session != Some(session_id)
            {
                s.activate_session(session_id);
                tx.instant();
            }
        });
    section = if expanded {
        section.grow(1.0).min_h(0.0)
    } else {
        section.shrink()
    };
    section = section.child(session_header(
        session, explorer, active, expanded, k, layer,
    ));
    if expanded {
        section = section
            .child(schema_section(s, session, explorer, k, layer))
            .child(tables_section(session, explorer, k));
    }
    section
}

fn session_header(
    session: &SessionInfo,
    explorer: &crate::explorer::Explorer,
    active: bool,
    expanded: bool,
    k: &'static Kit,
    layer: &mut Vec<El>,
) -> El {
    let t = Tokens::new(k);
    let session_id = session.session_id;
    let name = session.profile_name.clone();
    let toggle_label = if expanded {
        tf!("shell.session.collapse", name = session.profile_name)
    } else {
        tf!("shell.session.expand", name = session.profile_name)
    };
    let toggle = IconButton::new(if expanded {
        &ic::CHEVRON_DOWN
    } else {
        &ic::CHEVRON_RIGHT
    })
    .control_size(ControlSize::Small)
    .variant(IconButtonVariant::GhostMuted)
    .label(toggle_label.clone())
    .help(toggle_label)
    .on_press(move |s: &mut AppState| s.toggle_session_expanded(session_id))
    .build(k)
    .key(format!("session-toggle-{session_id}"));

    let menu_trigger = IconButton::new(&ic::OUTLINE_DOTS)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(tf!(
            "shell.session.actions_a11y",
            name = session.profile_name
        ))
        .help(t!("shell.session.actions_help"))
        .build(k)
        .key(format!("session-menu-trigger-{session_id}"));
    let mut menu = Menu::new(format!("session-menu-{session_id}"))
        .label(tf!("shell.session.menu_a11y", name = session.profile_name))
        .trigger(menu_trigger)
        .open_state(&explorer.menu, move |s: &mut AppState| {
            &mut s.explorer_mut(session_id).expect("session explorer").menu
        })
        .item(
            MenuItem::new(t!("common.action.disconnect"))
                .key(format!("session-action-disconnect-{session_id}"))
                .icon(&ic::CLOSE_SMALL)
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.sidebar_session_action(session_id, "disconnect");
                    tx.instant();
                }),
        );
    if crate::backup::backup_supported(session.kind) {
        menu = menu
            .item(
                MenuItem::new(t!("shell.session.backup"))
                    .key(format!("session-action-backup-{session_id}"))
                    .icon(&ic::ARCHIVE)
                    .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                        s.sidebar_session_action(session_id, "backup");
                        tx.instant();
                    }),
            )
            .item(
                MenuItem::new(t!("shell.session.restore"))
                    .key(format!("session-action-restore-{session_id}"))
                    .icon(&ic::ARROW_UP)
                    .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                        s.sidebar_session_action(session_id, "restore");
                        tx.instant();
                    }),
            );
    }
    let actions_menu = menu
        .separator()
        .item(
            MenuItem::new(t!("shell.connections.manage"))
                .key(format!("session-action-manager-{session_id}"))
                .icon(&ic::SETTINGS_GEAR)
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.sidebar_session_action(session_id, "manager");
                    tx.instant();
                }),
        )
        .build(k, layer);

    let kind = kind_logo(
        session.kind,
        KIND_LOGO_SIZE,
        if active { t.accent } else { t.icon_muted },
    )
    .key(format!("session-kind-logo-{session_id}"))
    .help(format!(
        "{} · {}",
        session.profile_name,
        db_kind_label(session.kind)
    ));

    row()
        .key(session_header_key(session_id))
        .role("button")
        .label(tf!(
            "shell.session.header_a11y",
            name = session.profile_name
        ))
        .description(if expanded {
            t!("shell.session.expanded_a11y")
        } else {
            t!("shell.session.collapsed_a11y")
        })
        .w_full()
        .h(32.0)
        .shrink()
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(t.radius_sm)
        .focusable(true)
        .focus_selected(active)
        .cursor(Cursor::Default)
        .fill(if active {
            t.pressed
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(t.hover)
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.activate_session(session_id);
            tx.instant();
        })
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            sidebar_header_key(session_id, s, ev, tx)
        })
        .child(
            el().key("session-active-bar")
                .pin(Some(0.0), Some(0.0), None, Some(0.0))
                .w(2.0)
                .fill(if active { t.accent } else { Color::TRANSPARENT })
                .a11y_hidden(),
        )
        .child(toggle)
        .child(
            el().key("session-status-dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(t.success)
                .shrink()
                .a11y_hidden(),
        )
        .child(kind)
        .child(
            text(name)
                .key("session-name")
                .font(k.ty.ui_medium)
                .color(if active { t.text } else { t.text_muted })
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .help(format!(
                    "{}@{} · {}",
                    session.server_info.user, session.server_info.database, session.profile_name
                )),
        )
        .child(actions_menu)
}

fn schema_section(
    s: &AppState,
    session: &SessionInfo,
    explorer: &crate::explorer::Explorer,
    k: &'static Kit,
    layer: &mut Vec<El>,
) -> El {
    let t = Tokens::new(k);
    let session_id = session.session_id;
    let schemas: &[SchemaInfo] = &explorer.schemas;
    let schema_options: Vec<SelectOption> = schemas
        .iter()
        .map(|schema| {
            let label = if schema.is_system {
                tf!("shell.schema.system_option", name = schema.name)
            } else {
                schema.name.clone()
            };
            SelectOption::new(schema.name.clone(), label)
        })
        .collect();
    let schema_placeholder = if explorer.schemas_loading && schemas.is_empty() {
        t!("shell.schema.loading")
    } else if schemas.is_empty() {
        t!("shell.schema.none")
    } else {
        t!("shell.schema.select_placeholder")
    };
    let schema_select = Select::options(schema_select_key(session_id), &schema_options)
        .label(t!("shell.schema.label"))
        .appearance(SelectAppearance::Field)
        .fill()
        .match_trigger_width()
        .current(explorer.selected_schema.as_deref())
        .placeholder(schema_placeholder)
        .open_state(&explorer.schema_select, move |s: &mut AppState| {
            &mut s
                .explorer_mut(session_id)
                .expect("session explorer")
                .schema_select
        })
        .on_choose(move |s: &mut AppState, id: &str, tx: &mut Tx| {
            s.select_schema_for(session_id, id);
            tx.instant();
        })
        .build(k, layer);

    let refresh: El = if explorer.schemas_loading {
        row()
            .size(20.0, 20.0)
            .shrink()
            .center()
            .child(Spinner::new().size(12.0).color(t.icon_muted).build(k))
            .a11y_hidden()
    } else {
        IconButton::new(&ic::REFRESH)
            .control_size(ControlSize::Regular)
            .variant(IconButtonVariant::GhostMuted)
            .label(t!("shell.schema.refresh_a11y"))
            .help(t!("shell.schema.refresh_help"))
            .on_press(move |s: &mut AppState| s.refresh_session(session_id))
            .build(k)
            .key(refresh_key(session_id))
    };
    let schema_title = row()
        .key(format!("schema-title-{session_id}"))
        .w_full()
        .shrink()
        .center_y()
        .justify_between()
        .gap(6.0)
        .child(
            text(t!("shell.schema.title").to_string())
                .font(t.micro)
                .color(t.text_faint),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(
                    text(schemas.len().to_string())
                        .font(t.numeric)
                        .color(t.text_faint),
                )
                .child(refresh),
        );

    let checkbox = Checkbox::new(s.include_system())
        .label(t!("shell.schema.show_system"))
        .on_toggle(move |s: &mut AppState| s.toggle_include_system_for(session_id))
        .build(k)
        .key(include_system_key(session_id));
    let mut include_row = row()
        .key(format!("include-system-row-{session_id}"))
        .w_full()
        .shrink()
        .gap(6.0)
        .center_y()
        .child(checkbox);
    if s.include_system() {
        include_row = include_row.child(
            Badge::new(system_schema_label(session.kind).to_string())
                .variant(BadgeVariant::Neutral)
                .build(k)
                .key(format!("include-system-badge-{session_id}"))
                .help(t!("shell.schema.system_included_help")),
        );
    }

    let mut schema_block = col()
        .key(format!("schema-block-{session_id}"))
        .w_full()
        .shrink()
        .gap(4.0)
        .px(PANEL_INSET)
        .pt(2.0)
        .pb(4.0)
        .child(schema_title)
        .child(schema_select)
        .child(include_row);
    if let Some(error) = &explorer.schemas_error {
        schema_block = schema_block.child(
            text(error.clone())
                .key(format!("schemas-error-{session_id}"))
                .font(k.ty.text_small)
                .color(t.danger)
                .wrap(),
        );
    }
    schema_block
}

fn tables_section(
    session: &SessionInfo,
    explorer: &crate::explorer::Explorer,
    k: &'static Kit,
) -> El {
    let t = Tokens::new(k);
    let session_id = session.session_id;
    let mut section = col()
        .key(format!("tables-section-{session_id}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0);

    if let Some(error) = &explorer.tables_error {
        return section.child(
            col()
                .key(format!("sidebar-error-{session_id}"))
                .w_full()
                .padding(8.0)
                .gap(6.0)
                .child(
                    text(t!("shell.tables.load_error").to_string())
                        .font(k.ty.ui_medium)
                        .color(t.text)
                        .wrap(),
                )
                .child(
                    text(error.clone())
                        .font(k.ty.text_small)
                        .color(t.danger)
                        .wrap(),
                ),
        );
    }
    if explorer.selected_schema.is_none() {
        let loading = explorer.schemas_loading;
        return section.child(message_body(
            k,
            if loading {
                t!("shell.tables.loading_schemas")
            } else {
                t!("shell.schema.none")
            },
            Some(t!("shell.tables.select_schema_help")),
        ));
    }

    let visible = explorer.visible_rows();
    let table_count = explorer.tables.len();
    let count_label = format!("{}/{}", visible.len(), table_count);
    let tables_title = row()
        .key(format!("tables-title-{session_id}"))
        .w_full()
        .shrink()
        .center_y()
        .justify_between()
        .gap(6.0)
        .child(
            text(t!("shell.tables.title").to_string())
                .font(t.micro)
                .color(t.text_faint),
        )
        .child(text(count_label).font(t.numeric).color(t.text_faint));

    let mut filter = TextInput::new(&explorer.filter)
        .label(t!("shell.tables.filter_a11y"))
        .placeholder(t!("shell.tables.filter_placeholder"))
        .leading_icon(&ic::MAGNIFYING_GLASS)
        .width(None)
        .height(28.0)
        .on_edit(move |s: &mut AppState| {
            &mut s.explorer_mut(session_id).expect("session explorer").filter
        })
        .on_change(move |s: &mut AppState, _tx: &mut Tx| {
            if let Some(explorer) = s.explorer_mut(session_id) {
                explorer.sync_filter();
            }
        })
        .on_focus_change(move |s: &mut AppState, focused: bool, tx: &mut Tx| {
            if focused
                && s.conn.session(session_id).is_some()
                && s.conn.active_session != Some(session_id)
            {
                s.activate_session(session_id);
                tx.instant();
            }
        })
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            crate::state::filter_key_for(session_id, s, ev, tx)
        });
    if !explorer.filter.text.is_empty() {
        filter = filter
            .clear_button()
            .clear_button_label(t!("shell.tables.filter_clear_a11y"))
            .on_action(move |s: &mut AppState, tx: &mut Tx| {
                if let Some(explorer) = s.explorer_mut(session_id) {
                    explorer.clear_filter();
                }
                tx.focus(table_filter_key(session_id), false);
                tx.instant();
            });
    }
    let filter = filter
        .build(k)
        .key(table_filter_key(session_id))
        .shrink()
        .min_w(0.0);

    let filter_block = col()
        .key(format!("tables-block-{session_id}"))
        .w_full()
        .shrink()
        .gap(4.0)
        .px(PANEL_INSET)
        .pb(4.0)
        .child(tables_title)
        .child(filter);
    section = section.child(filter_block);

    if explorer.tables_loading && table_count == 0 {
        return section.child(message_body(k, t!("shell.tables.loading"), None));
    }
    if visible.is_empty() {
        let empty = if table_count == 0 {
            t!("shell.tables.empty")
        } else {
            t!("shell.tables.no_match")
        };
        return section.child(message_body(k, empty, None));
    }

    let kit: &'static Kit = k;
    let list = col()
        .key(table_virtual_key(session_id))
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            visible.len(),
            SIDEBAR_ROW_HEIGHT,
            move |s: &AppState, i: usize| match virtual_row(s, session_id, i) {
                Some(table) => Cow::Owned(row_key_for(session_id, &table.schema, &table.name)),
                None => Cow::Borrowed("table-missing"),
            },
            move |s: &AppState, i: usize| build_row(s, session_id, i, kit),
        );
    section = section.child(
        col()
            .key(table_list_key(session_id))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_fade(ScrollFade::strength(LIST_EDGE_FADE))
            // Keyboard navigation keeps the selected row clear of the fade.
            .scroll_margin(LIST_EDGE_FADE)
            .px(PANEL_INSET)
            .pb(6.0)
            .role("listbox")
            .label(t!("shell.tables.list_a11y"))
            .focusable(true)
            .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
                sidebar_list_key(session_id, s, ev, tx)
            })
            .child(list),
    );
    if !explorer.tables_loading {
        section = section.child(
            row()
                .key(format!("table-hint-{session_id}"))
                .w_full()
                .shrink()
                .px(8.0)
                .py(3.0)
                .gap(6.0)
                .center_y()
                .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
                .child(
                    text(t!("shell.tables.hint_data").to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                )
                .child(
                    text("·".to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                )
                .child(
                    text(t!("shell.tables.hint_structure").to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                ),
        );
    }
    section
}

fn build_row(s: &AppState, session_id: Uuid, i: usize, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let Some(table) = virtual_row(s, session_id, i) else {
        return el().key("table-missing").h(SIDEBAR_ROW_HEIGHT);
    };
    let explorer = s.explorer(session_id);
    let key = row_key_for(session_id, &table.schema, &table.name);
    let selected = explorer
        .is_some_and(|explorer| explorer.selected_table_key.as_deref() == Some(key.as_str()));
    let needle = explorer.map(|e| e.filter_needle()).unwrap_or_default();
    let schema = table.schema.clone();
    let name = table.name.clone();
    let kind = table.kind;
    let estimated = table.estimated_rows;
    let size_bytes = table.size_bytes;
    let rows_detail = s
        .prefs
        .sidebar_show_rows
        .then_some(estimated)
        .flatten()
        .map(|rows| format_compact(Some(rows)));
    let size_detail = s
        .prefs
        .sidebar_show_size
        .then_some(size_bytes)
        .flatten()
        .map(|bytes| format_bytes(Some(bytes as f64)));
    let table_icon = table_kind_icon(kind);
    let spans = super::match_spans(k, &t, crate::explorer::highlight_range(&name, &needle));
    let label = if spans.is_empty() {
        text(name.clone())
    } else {
        rich(name.clone(), spans)
    };
    let ink = if selected { t.text } else { t.text_muted };
    let label = label
        .key("label")
        .font(t.table_name)
        .color(ink)
        .truncate()
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let select_key = key.clone();
    let double_schema = schema.clone();
    let double_name = name.clone();
    let menu_schema = schema.clone();
    let menu_name = name.clone();
    let mut description = format!(
        "{} · {}.{}{}",
        table_kind_label(kind),
        schema,
        name,
        table
            .comment
            .as_deref()
            .map(|comment| format!(" — {comment}"))
            .unwrap_or_default()
    );
    if let Some(rows) = estimated {
        description.push_str(&tf!(
            "shell.tables.row_estimate",
            rows = format_compact(Some(rows))
        ));
    }
    if let Some(bytes) = size_bytes {
        description.push_str(&format!(" · {}", format_bytes(Some(bytes as f64))));
    }
    let mut r = row()
        .key(key.clone())
        .w_full()
        .h(SIDEBAR_ROW_HEIGHT)
        .pl(8.0)
        .pr(8.0)
        .gap(6.0)
        .center_y()
        .radius(t.radius_sm)
        .focusable(true)
        .focus_selected(selected)
        .role("option")
        .label(format!("{} {}", table_kind_label(kind), name))
        .description(description.clone())
        .help(description)
        .cursor(Cursor::Default);
    r = if selected {
        r.fill(t.pressed)
    } else {
        r.hover_fill(t.hover)
    };
    r = r
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.sidebar_select_table(session_id, select_key.clone());
            tx.instant();
        })
        .on_secondary_press(move |s: &mut AppState, point, tx: &mut Tx| {
            s.open_table_menu(TableMenu {
                session_id,
                schema: menu_schema.clone(),
                name: menu_name.clone(),
                point,
            });
            tx.instant();
        })
        .on_double_press(move |s: &mut AppState, tx: &mut Tx| {
            s.sidebar_open_table(
                session_id,
                TabKind::Data,
                TableRef {
                    schema: double_schema.clone(),
                    name: double_name.clone(),
                },
                estimated,
            );
            tx.instant();
        })
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            sidebar_row_key(session_id, s, ev, tx)
        })
        .child(
            icon(table_icon, 16.0)
                .key("icon")
                .color(if selected { t.accent } else { t.icon_faint })
                .shrink()
                .a11y_hidden(),
        )
        .child(label);
    if let Some(rows) = rows_detail {
        r = r.child(
            text(rows)
                .key("detail-rows")
                .font(t.numeric)
                .color(t.text_faint)
                .shrink()
                .a11y_hidden(),
        );
    }
    if let Some(size) = size_detail {
        r = r.child(
            text(size)
                .key("detail-size")
                .font(t.numeric)
                .color(t.text_faint)
                .align(Align::End)
                .min_w(58.0)
                .shrink()
                .a11y_hidden(),
        );
    }
    r
}

fn header(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let mut root = col().key("sidebar-header-content").w_full().gap(6.0);

    // Compact header: the per-session sections below carry the open sessions,
    // so "+" opens a menu with saved profiles that are not connected yet plus
    // the connection manager actions.
    let trigger = IconButton::new(&ic::PLUS)
        .control_size(ControlSize::Regular)
        .variant(IconButtonVariant::GhostMuted)
        .label(t!("shell.connections.label_a11y"))
        .help(t!("shell.connections.add_help"))
        .build(k)
        .key("manage-connections");
    let mut menu = Menu::new("connections-menu")
        .label(t!("shell.connections.label_a11y"))
        .trigger(trigger)
        .open_state(&s.conn.menu, |s: &mut AppState| &mut s.conn.menu);
    let mut has_saved = false;
    for profile in &s.conn.profiles {
        if s.conn.session_for_profile(profile.id).is_some() {
            continue;
        }
        has_saved = true;
        let profile_id = profile.id;
        menu = menu.item(
            MenuItem::new(profile.name.clone())
                .key(format!("connect-profile-{profile_id}"))
                .icon(db_kind_icon(profile.kind))
                .description(format!("{}:{}", profile.host, profile.port))
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.connect_profile(profile_id);
                    tx.instant();
                }),
        );
    }
    if has_saved {
        menu = menu.separator();
    }
    let menu_el = menu
        .item(
            MenuItem::new(t!("shell.connections.new"))
                .key("connections-new")
                .icon(&ic::PLUS)
                .on_select_tx(|s: &mut AppState, tx: &mut Tx| {
                    s.open_manager_new();
                    tx.instant();
                }),
        )
        .item(
            MenuItem::new(t!("shell.connections.manage"))
                .key("connections-manage")
                .icon(&ic::SETTINGS_GEAR)
                .on_select_tx(|s: &mut AppState, tx: &mut Tx| {
                    s.open_manager();
                    tx.instant();
                }),
        )
        .build(k, layer);

    let connecting_label = s
        .conn
        .connecting_profile
        .and_then(|id| s.conn.profile(id))
        .map(|profile| tf!("shell.connections.connecting", name = profile.name));
    let dot_color = if connecting_label.is_some() {
        t.accent
    } else if s.conn.active_session.is_some() {
        t.success
    } else {
        t.icon_faint
    };
    let dot = el()
        .size(7.0, 7.0)
        .radius(3.5)
        .fill(dot_color)
        .shrink()
        .a11y_hidden();

    let title_row = row()
        .key("connection-title")
        .w_full()
        .center_y()
        .justify_between()
        .gap(6.0)
        .child(
            row()
                .key("connection-title-label")
                .gap(6.0)
                .center_y()
                .child(dot)
                .child(
                    text(t!("shell.connections.title").to_string())
                        .font(t.micro)
                        .color(t.text_faint),
                ),
        )
        .child(menu_el);
    let mut connection_block = col()
        .key("connection-block")
        .w_full()
        .gap(4.0)
        .child(title_row);
    if let Some(label) = connecting_label {
        connection_block = connection_block.child(
            row()
                .key("connecting-status")
                .w_full()
                .shrink()
                .px(2.0)
                .gap(6.0)
                .center_y()
                .child(Spinner::new().size(11.0).color(t.icon_muted).build(k))
                .child(
                    text(label)
                        .font(k.ty.text_small)
                        .color(t.text_muted)
                        .truncate(),
                ),
        );
    }
    if let Some(error) = &s.conn.connect_error {
        connection_block = connection_block.child(
            text(error.clone())
                .key("connect-error")
                .font(k.ty.text_small)
                .color(t.danger)
                .wrap(),
        );
    }
    if let Some(error) = &s.conn.profiles_error {
        connection_block = connection_block.child(
            text(tf!("shell.connections.load_error", error = error))
                .key("profiles-error")
                .font(k.ty.text_small)
                .color(t.danger)
                .wrap(),
        );
    }
    root = root.child(connection_block);
    root
}

fn sidebar_header_key(session_id: Uuid, s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.alt || ev.mods.ctrl {
        return false;
    }
    let sessions: Vec<Uuid> = s
        .conn
        .sessions
        .iter()
        .map(|session| session.session_id)
        .collect();
    let Some(index) = sessions.iter().position(|id| *id == session_id) else {
        return false;
    };
    match ev.key {
        Key::Down | Key::Up => {
            let next = if ev.key == Key::Down {
                (index + 1).min(sessions.len().saturating_sub(1))
            } else {
                index.saturating_sub(1)
            };
            let target_session = sessions[next];
            s.activate_session(target_session);
            tx.focus(session_header_key(target_session), false);
            tx.instant();
            true
        }
        Key::Home | Key::End => {
            let target_session = if ev.key == Key::Home {
                sessions[0]
            } else {
                sessions[sessions.len() - 1]
            };
            s.activate_session(target_session);
            tx.focus(session_header_key(target_session), false);
            tx.instant();
            true
        }
        Key::Right => {
            s.set_session_expanded(session_id, true);
            s.activate_session(session_id);
            tx.instant();
            true
        }
        Key::Left => {
            s.set_session_expanded(session_id, false);
            s.activate_session(session_id);
            tx.instant();
            true
        }
        Key::Enter => {
            let expanded = s
                .explorer(session_id)
                .is_some_and(|explorer| explorer.expanded);
            s.activate_session(session_id);
            if expanded {
                tx.focus(table_filter_key(session_id), true);
            } else {
                s.set_session_expanded(session_id, true);
            }
            tx.instant();
            true
        }
        _ => false,
    }
}

fn sidebar_list_key(session_id: Uuid, s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    sidebar_row_key(session_id, s, ev, tx)
}

fn sidebar_row_key(session_id: Uuid, s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.alt || ev.mods.ctrl {
        return false;
    }
    match ev.key {
        Key::Down => crate::state::sidebar_move_selection(s, session_id, 1, tx),
        Key::Up => crate::state::sidebar_move_selection(s, session_id, -1, tx),
        Key::Home => sidebar_select_edge(s, session_id, false, tx),
        Key::End => sidebar_select_edge(s, session_id, true, tx),
        Key::Enter => {
            let kind = if ev.mods.shift {
                TabKind::Structure
            } else {
                TabKind::Data
            };
            let Some((table, estimated)) = s.explorer(session_id).and_then(|explorer| {
                let selected_key = explorer.selected_table_key.as_deref()?;
                let visible = explorer.visible_rows();
                let is_visible = visible.iter().any(|&index| {
                    explorer
                        .tables
                        .get(index)
                        .is_some_and(|table| crate::explorer::table_key_of(table) == selected_key)
                });
                is_visible.then(|| explorer.selected_table_ref()).flatten()
            }) else {
                return false;
            };
            s.sidebar_open_table(session_id, kind, table, estimated);
            tx.instant();
            true
        }
        Key::Text(ref text) if text == "/" && !ev.mods.shift => {
            if s.conn.active_session != Some(session_id) {
                s.activate_session(session_id);
            }
            tx.focus(table_filter_key(session_id), true);
            tx.instant();
            true
        }
        _ => false,
    }
}

fn sidebar_select_edge(s: &mut AppState, session_id: Uuid, last: bool, tx: &mut Tx) -> bool {
    if s.conn.session(session_id).is_none() {
        return false;
    }
    if s.conn.active_session != Some(session_id) {
        s.activate_session(session_id);
    }
    let target = {
        let Some(explorer) = s.explorer_mut(session_id) else {
            return false;
        };
        let visible = explorer.visible_rows();
        let row_index = if last {
            visible.last().copied()
        } else {
            visible.first().copied()
        };
        let Some(row_index) = row_index else {
            return false;
        };
        let Some(table) = explorer.tables.get(row_index) else {
            return false;
        };
        let key = crate::explorer::table_key(&table.schema, &table.name);
        let schema = table.schema.clone();
        let name = table.name.clone();
        explorer.selected_table_key = Some(key);
        (schema, name)
    };
    let (schema, name) = target;
    let row = row_key_for(session_id, &schema, &name);
    tx.scroll_into_view(row.clone());
    tx.focus(row, false);
    tx.instant();
    true
}

fn message_body(k: &Kit, heading: &str, detail: Option<&str>) -> El {
    let t = Tokens::new(k);
    let mut body = col()
        .key("sidebar-message")
        .w_full()
        .padding(12.0)
        .gap(4.0)
        .child(
            text(heading.to_string())
                .font(k.ty.ui)
                .color(t.text_muted)
                .wrap(),
        );
    if let Some(detail) = detail {
        body = body.child(
            text(detail.to_string())
                .font(k.ty.text_small)
                .color(t.text_faint)
                .wrap(),
        );
    }
    body
}

/// Draggable (and keyboard-resizable) strip between sidebar and panel.
pub fn resize_handle(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let width = s.prefs.sidebar_width;
    el().key("sidebar-resize")
        .w(RESIZE_STRIP_WIDTH)
        .h_full()
        .shrink()
        .cursor(Cursor::ResizeEw)
        .focusable(true)
        .role("separator")
        .label(t!("shell.sidebar.resize_a11y"))
        .help(tf!(
            "shell.sidebar.resize_help",
            width = format!("{width:.0}")
        ))
        .radius(2.0)
        .hover_fill(t.hover)
        .press_fill(t.pressed)
        .on_drag(
            |s: &mut AppState, d: &mut rune::Drag, tx: &mut Tx| match d.phase {
                rune::Phase::Down => {
                    s.sidebar_drag_start = Some(s.prefs.sidebar_width);
                }
                rune::Phase::Move => {
                    let start = s.sidebar_drag_start.unwrap_or(s.prefs.sidebar_width);
                    s.set_sidebar_width(start + d.dx);
                    tx.instant();
                }
                rune::Phase::Up => {
                    s.sidebar_drag_start = None;
                    s.persist_prefs();
                    tx.instant();
                }
            },
        )
        .on_key(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            let width = s.prefs.sidebar_width;
            let next = match ev.key {
                Key::Left => Some(width - SIDEBAR_STEP),
                Key::Right => Some(width + SIDEBAR_STEP),
                Key::Home => Some(SIDEBAR_MIN_WIDTH),
                Key::End => Some(SIDEBAR_MAX_WIDTH),
                _ => None,
            };
            if let Some(next) = next {
                s.set_sidebar_width(next);
                s.persist_prefs();
                tx.instant();
                true
            } else {
                false
            }
        })
}

/// The inset rounded content panel on the right of the sidebar.
pub fn panel(
    s: &AppState,
    k: &'static Kit,
    left_margin: f32,
    cx: &rune::Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    let t = Tokens::new(k);
    let content = match s.active_tab() {
        Some(tab) => crate::ui::tab_content::view(s, tab, k, cx, layer),
        None => crate::ui::welcome::view(s, k, cx),
    };
    let box_el = col()
        .key("panel")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .radius(t.panel_radius)
        .fill(t.panel)
        .border(1.0, t.border)
        .clip_rounded(t.panel_radius)
        .child(
            col()
                .key("panel-content")
                .w_full()
                .h_full()
                .min_h(0.0)
                .min_w(0.0)
                .child(content),
        );
    col()
        .key("panel-slot")
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .ml(left_margin)
        .mr(PANEL_INSET)
        .mt(PANEL_INSET)
        .mb(PANEL_INSET)
        .child(box_el)
}
