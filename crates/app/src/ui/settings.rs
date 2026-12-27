//! Rune view of the OpenCode-style Settings dialog: left section navigation
//! (Appearance, Query & limits, Data grid, MCP, Backup tools, and Debug in
//! debug builds) with the active section on the right, plus the nested MCP
//! enable confirmation dialog.

use crate::i18n::{Language, localize_error};
use rune::{Color, Cursor, El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, RadioGroup, RadioItem,
    SegmentedControl, Spinner, Switch, TextInput,
};
#[cfg(debug_assertions)]
use rune_kit::{Checkbox, Select, SelectAppearance, SelectOption, State};
use rune_theme_opencode::icons as ic;

use crate::backup::{BackupToolName, tool_version_label};
use crate::limits::{DEFAULT_LIMITS, HARD_MAX_ROWS, MAX_CELL_CHARS_LIMIT};
use crate::mcp::one_line_preview;
#[cfg(debug_assertions)]
use crate::settings::{DEBUG_SEED_DEFAULT_ROWS, DEBUG_SEED_PRESETS};
use crate::settings::{
    MAX_SESSION_TIMEOUT_MS, SettingsSection, ToolsBusy, mcp_client_hint, resolve_mcp_setups,
};
use crate::state::AppState;
use crate::theme::ThemeMode;
use crate::tokens::{Tokens, format_integer};
use crate::ui::{KIND_LOGO_SIZE, kind_logo};
#[cfg(debug_assertions)]
use app_core::debug_seed::{SEED_DEFAULT_SCHEMA, SEED_MAX_ROWS, supports_seed};

const MONO_SIZE: f32 = 13.0;

fn mono_style(k: &Kit, size: f32) -> TextStyle {
    TextStyle {
        size: k.text_size(size),
        line_height: k.text_size(size + 5.0),
        ..k.ty.mono
    }
}

fn micro(k: &Kit, label: &str) -> El {
    let t = Tokens::new(k);
    text(label.to_string()).font(t.micro).color(t.text_faint)
}

fn body_text(k: &Kit, value: &str) -> El {
    let t = Tokens::new(k);
    text(value.to_string())
        .font(k.ty.ui_compact)
        .color(t.text_muted)
        .wrap()
}

pub fn build(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let mut select_layer = Vec::new();
    let body = row()
        .key("settings-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_stretch()
        .child(nav(s, k))
        .child(content_pane(s, k, &mut select_layer));

    let description = if cfg!(debug_assertions) {
        t!("settings.dialog.description_debug")
    } else {
        t!("settings.dialog.description")
    };
    Dialog::new("settings", t!("settings.dialog.title"))
        .description(description)
        .open(true)
        .width(920.0)
        .height(660.0)
        .layer_margin(32.0)
        .body_padded(false)
        .close_disabled(s.settings.saving)
        .on_close(|s: &mut AppState| s.close_settings())
        .child(body)
        .footer(footer(s, k))
        .build(k, layer);
    layer.extend(select_layer);
    let _ = t;
}

fn nav(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mut list = col().key("settings-nav").w_full().gap(2.0).px(8.0).py(8.0);
    for section in SettingsSection::ALL {
        let selected = s.settings.section == section;
        let item_row = row()
            .key(format!("settings-nav-{}", section.key()))
            .role("tab")
            .label(section.label())
            .w_full()
            .h(32.0)
            .shrink()
            .px(10.0)
            .gap(8.0)
            .center_y()
            .radius(t.radius_sm)
            .fill(if selected {
                t.pressed
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(t.hover)
            .cursor(Cursor::Pointer)
            .focusable(true)
            .on_press(move |s: &mut AppState| s.set_settings_section(section))
            .child(
                text(section.label().to_string())
                    .font(if selected {
                        k.ty.ui_medium
                    } else {
                        k.ty.ui_compact
                    })
                    .color(if selected { t.text } else { t.text_muted }),
            );
        list = list.child(item_row);
    }
    col()
        .key("settings-nav-pane")
        .w(196.0)
        .shrink()
        .h_full()
        .min_h(0.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(list)
}

fn content_pane(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    #[cfg(not(debug_assertions))]
    let _ = layer;
    let t = Tokens::new(k);
    let section = s.settings.section;
    let (description, pane) = match section {
        SettingsSection::Appearance => {
            (t!("settings.appearance.description"), appearance_pane(s, k))
        }
        SettingsSection::QueryLimits => (t!("settings.query.description"), query_pane(s, k)),
        SettingsSection::Grid => (t!("settings.grid.description"), grid_pane(s, k)),
        SettingsSection::Mcp => (t!("settings.mcp.description"), mcp_pane(s, k)),
        SettingsSection::BackupTools => (t!("settings.tools.description"), backup_tools_pane(s, k)),
        #[cfg(debug_assertions)]
        SettingsSection::Debug => (t!("settings.debug.description"), debug_pane(s, k, layer)),
    };
    let header = col()
        .key("settings-pane-header")
        .w_full()
        .shrink()
        .gap(3.0)
        .px(20.0)
        .pt(16.0)
        .pb(10.0)
        .child(
            text(section.label().to_string())
                .key("settings-pane-title")
                .font(TextStyle {
                    size: k.text_size(16.0),
                    weight: 600.0,
                    line_height: k.text_size(22.0),
                    ..k.ty.body_medium
                })
                .color(t.text),
        )
        .child(
            text(description.to_string())
                .key("settings-pane-description")
                .font(k.ty.ui_compact)
                .color(t.text_muted)
                .wrap(),
        );
    let scroll = col()
        .key("settings-pane")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .key(format!("settings-pane-{}", section.key()))
                .w_full()
                .px(20.0)
                .pb(16.0)
                .gap(14.0)
                .child(pane),
        );
    col()
        .key("settings-content")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .min_h(0.0)
        .child(header)
        .child(scroll)
}

fn footer(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let saving = s.settings.saving;
    let loading = s.settings.limits_loading;
    let mut row_el = row()
        .key("settings-footer")
        .w_full()
        .gap(8.0)
        .center_y()
        .justify_end();
    if s.settings.saved {
        row_el = row_el.child(
            row()
                .key("settings-saved")
                .role("status")
                .gap(5.0)
                .center_y()
                .child(rune::icon(&ic::CHECK, 14.0).color(t.success))
                .child(
                    text(t!("settings.footer.saved").to_string())
                        .font(k.ty.ui_compact)
                        .color(t.success),
                ),
        );
    }
    row_el = row_el.child(el().grow(1.0));
    row_el = row_el
        .child(
            Button::new(t!("common.action.close"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .disabled(saving)
                .on_press(|s: &mut AppState| s.close_settings())
                .build(k)
                .key("settings-close"),
        )
        .child(
            Button::new(if saving {
                t!("settings.footer.saving")
            } else {
                t!("common.action.save")
            })
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Large)
            .disabled(saving || loading)
            .help(t!("settings.footer.save_help"))
            .on_press(|s: &mut AppState| s.settings_save())
            .build(k)
            .key("settings-save"),
        );
    row_el
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

fn appearance_pane(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mode = s.prefs.theme;
    let group = RadioGroup::new()
        .key("settings-theme")
        .label(t!("settings.appearance.theme_label"))
        .gap(10.0)
        .item(
            RadioItem::new(ThemeMode::System.label(), mode == ThemeMode::System)
                .key("settings-theme-system")
                .description(t!("settings.appearance.system_help"))
                .on_select_tx(|s: &mut AppState, tx: &mut Tx| {
                    s.settings_set_theme(ThemeMode::System, tx)
                }),
        )
        .item(
            RadioItem::new(ThemeMode::Light.label(), mode == ThemeMode::Light)
                .key("settings-theme-light")
                .description(t!("settings.appearance.light_help"))
                .on_select_tx(|s: &mut AppState, tx: &mut Tx| {
                    s.settings_set_theme(ThemeMode::Light, tx)
                }),
        )
        .item(
            RadioItem::new(ThemeMode::Dark.label(), mode == ThemeMode::Dark)
                .key("settings-theme-dark")
                .description(t!("settings.appearance.dark_help"))
                .on_select_tx(|s: &mut AppState, tx: &mut Tx| {
                    s.settings_set_theme(ThemeMode::Dark, tx)
                }),
        )
        .build(k);

    let card = col()
        .key("settings-appearance-theme-card")
        .w_full()
        .gap(10.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.appearance.theme_heading")))
        .child(group);

    let language = s.prefs.language;
    let language_item = |value: Language, key: &'static str| {
        RadioItem::new(value.label(), language == value)
            .key(key)
            .on_select_tx(move |s: &mut AppState, tx: &mut Tx| s.settings_set_language(value, tx))
    };
    let language_group = RadioGroup::new()
        .key("settings-language")
        .label(t!("settings.appearance.language_label"))
        .gap(10.0)
        .item(
            language_item(Language::System, "settings-language-system")
                .description(t!("settings.appearance.language_system_help")),
        )
        .item(language_item(Language::English, "settings-language-en"))
        .item(language_item(Language::German, "settings-language-de"))
        .build(k);

    let language_card = col()
        .key("settings-appearance-language-card")
        .w_full()
        .gap(10.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.appearance.language_heading")))
        .child(language_group);

    let rows_switch = Switch::new(s.prefs.sidebar_show_rows)
        .label(t!("settings.appearance.show_row_count"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.prefs.sidebar_show_rows;
            s.settings_set_sidebar_show_rows(next, tx);
        })
        .build(k)
        .key("settings-sidebar-rows");
    let size_switch = Switch::new(s.prefs.sidebar_show_size)
        .label(t!("settings.appearance.show_table_size"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.prefs.sidebar_show_size;
            s.settings_set_sidebar_show_size(next, tx);
        })
        .build(k)
        .key("settings-sidebar-size");

    let sidebar_card = col()
        .key("settings-appearance-sidebar-card")
        .w_full()
        .gap(10.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.appearance.sidebar_heading")))
        .child(
            col()
                .w_full()
                .gap(12.0)
                .child(switch_row_content(
                    k,
                    t!("settings.appearance.show_row_count"),
                    t!("settings.appearance.show_row_count_help"),
                    rows_switch,
                ))
                .child(switch_row_content(
                    k,
                    t!("settings.appearance.show_table_size"),
                    t!("settings.appearance.show_table_size_help"),
                    size_switch,
                )),
        );

    let restore_switch = Switch::new(s.prefs.restore_session)
        .label(t!("settings.appearance.restore_session"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.prefs.restore_session;
            s.settings_set_restore_session(next, tx);
        })
        .build(k)
        .key("settings-restore-session");
    let startup_card = col()
        .key("settings-appearance-startup-card")
        .w_full()
        .gap(10.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.appearance.startup_heading")))
        .child(switch_row_content(
            k,
            t!("settings.appearance.restore_session"),
            t!("settings.appearance.restore_session_help"),
            restore_switch,
        ));

    col()
        .key("settings-appearance")
        .w_full()
        .gap(14.0)
        .child(card)
        .child(language_card)
        .child(sidebar_card)
        .child(startup_card)
        .child(
            text(t!("settings.appearance.footnote").to_string())
                .font(k.ty.text_small)
                .color(t.text_faint)
                .wrap(),
        )
}

// ---------------------------------------------------------------------------
// Query limits
// ---------------------------------------------------------------------------

fn numeric_input(s: &AppState, k: &'static Kit, field: &'static str) -> El {
    let style = mono_style(k, MONO_SIZE);
    let disabled = s.settings.saving;
    match field {
        "max_rows" => TextInput::new(&s.settings.max_rows)
            .label(t!("settings.query.max_rows"))
            .placeholder("500")
            .text_style(style)
            .width(Some(150.0))
            .height(32.0)
            .disabled(disabled)
            .on_edit(|s: &mut AppState| &mut s.settings.max_rows)
            .on_change(|s: &mut AppState, _tx: &mut Tx| s.settings_clear_form_status())
            .on_submit(|s: &mut AppState, _tx: &mut Tx| s.settings_save())
            .build(k)
            .key("settings-max-rows"),
        "max_cell_chars" => TextInput::new(&s.settings.max_cell_chars)
            .label(t!("settings.query.max_cell_chars"))
            .placeholder("10000")
            .text_style(style)
            .width(Some(150.0))
            .height(32.0)
            .disabled(disabled)
            .on_edit(|s: &mut AppState| &mut s.settings.max_cell_chars)
            .on_change(|s: &mut AppState, _tx: &mut Tx| s.settings_clear_form_status())
            .on_submit(|s: &mut AppState, _tx: &mut Tx| s.settings_save())
            .build(k)
            .key("settings-max-cell-chars"),
        _ => TextInput::new(&s.settings.timeout_ms)
            .label(t!("settings.query.session_timeout"))
            .placeholder("30000")
            .text_style(style)
            .width(Some(150.0))
            .height(32.0)
            .disabled(disabled)
            .on_edit(|s: &mut AppState| &mut s.settings.timeout_ms)
            .on_change(|s: &mut AppState, _tx: &mut Tx| s.settings_clear_form_status())
            .on_submit(|s: &mut AppState, _tx: &mut Tx| s.settings_save())
            .build(k)
            .key("settings-timeout"),
    }
}

fn labelled_field(k: &Kit, title: &str, hint: String, control: El) -> El {
    let t = Tokens::new(k);
    row()
        .w_full()
        .gap(12.0)
        .items_start()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text(title.to_string()).font(k.ty.ui).color(t.text))
                .child(text(hint).font(k.ty.text_small).color(t.text_faint).wrap()),
        )
        .child(col().shrink().child(control))
}

fn query_pane(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let saving = s.settings.saving;
    let hint_style = k.ty.text_small;
    let _ = hint_style;
    let mut root = col().key("settings-query").w_full().gap(14.0);

    // Query limits card
    let mut limits_card = col()
        .key("settings-query-limits")
        .w_full()
        .gap(10.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(8.0)
                .child(micro(k, t!("settings.query.limits_heading")))
                .child(
                    Button::new(t!("settings.query.defaults"))
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .icon(&ic::REFRESH)
                        .disabled(saving)
                        .help(tf!(
                            "settings.query.defaults_help",
                            rows = DEFAULT_LIMITS.max_rows,
                            chars = DEFAULT_LIMITS.max_cell_chars
                        ))
                        .on_press(|s: &mut AppState| s.settings_reset_limits_fields())
                        .build(k)
                        .key("settings-defaults"),
                ),
        )
        .child(body_text(k, t!("settings.query.limits_body")))
        .child(labelled_field(
            k,
            t!("settings.query.max_rows"),
            tf!(
                "settings.query.max_rows_help",
                max = format_integer(HARD_MAX_ROWS as i64)
            ),
            numeric_input(s, k, "max_rows"),
        ))
        .child(labelled_field(
            k,
            t!("settings.query.max_cell_chars"),
            tf!(
                "settings.query.max_cell_chars_help",
                max = format_integer(MAX_CELL_CHARS_LIMIT as i64)
            ),
            numeric_input(s, k, "max_cell_chars"),
        ));
    if s.settings.limits_loading {
        limits_card = limits_card.child(
            row()
                .key("settings-limits-loading")
                .role("status")
                .gap(6.0)
                .center_y()
                .child(
                    Spinner::new()
                        .size(k.text_size(12.0))
                        .color(t.icon_muted)
                        .build(k),
                )
                .child(
                    text(t!("settings.query.reading").to_string())
                        .font(k.ty.ui_compact)
                        .color(t.text_muted),
                ),
        );
    }
    root = root.child(limits_card);

    // Statement timeout card
    let mut timeout_card = col()
        .key("settings-timeout-card")
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.query.timeout_heading")));
    if let Some(session) = s.conn.active() {
        let profile_default = s
            .conn
            .profile(session.profile_id)
            .map(|profile| format_integer(profile.statement_timeout_ms as i64))
            .unwrap_or_else(|| "—".to_string());
        timeout_card = timeout_card
            .child(body_text(
                k,
                &tf!("settings.query.timeout_body", name = session.profile_name),
            ))
            .child(labelled_field(
                k,
                t!("settings.query.session_timeout"),
                tf!(
                    "settings.query.session_timeout_help",
                    profile = profile_default,
                    max = format_integer(MAX_SESSION_TIMEOUT_MS as i64)
                ),
                numeric_input(s, k, "timeout"),
            ));
    } else {
        timeout_card = timeout_card.child(body_text(k, t!("settings.query.no_session")));
    }
    root = root.child(timeout_card);

    if let Some(error) = &s.settings.form_error {
        root = root.child(
            text(error.clone())
                .key("settings-form-error")
                .role("alert")
                .w_full()
                .radius(t.radius_sm)
                .fill(k.c.danger.bg)
                .border(1.0, k.alpha(k.c.danger.fg, 0.5))
                .px(10.0)
                .py(7.0)
                .font(k.ty.ui_compact)
                .color(t.danger)
                .wrap(),
        );
    }
    if let Some(error) = &s.settings.backend_error {
        root = root.child(crate::ui::error_box::error_details(
            k,
            error,
            "settings-error",
        ));
    }
    root
}

// ---------------------------------------------------------------------------
// Data grid
// ---------------------------------------------------------------------------

fn switch_row_content(k: &Kit, title: &str, hint: &str, switch: El) -> El {
    let t = Tokens::new(k);
    row()
        .w_full()
        .gap(16.0)
        .items_start()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text(title.to_string()).font(k.ty.ui).color(t.text))
                .child(
                    text(hint.to_string())
                        .font(k.ty.text_small)
                        .color(t.text_faint)
                        .wrap(),
                ),
        )
        .child(col().shrink().pt(2.0).child(switch))
}

fn switch_row(k: &Kit, title: &str, hint: &str, switch: El) -> El {
    let t = Tokens::new(k);
    switch_row_content(k, title, hint, switch)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(11.0)
}

fn grid_pane(s: &AppState, k: &'static Kit) -> El {
    let prefs = s.grid_prefs.prefs();
    let grid_lines_switch = Switch::new(prefs.grid_lines)
        .label(t!("settings.grid.lines"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.grid_prefs.prefs().grid_lines;
            s.settings_set_grid_lines(next, tx);
        })
        .build(k)
        .key("settings-grid-lines");
    let color_switch = Switch::new(prefs.color_booleans)
        .label(t!("settings.grid.color_booleans"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.grid_prefs.prefs().color_booleans;
            s.settings_set_color_booleans(next, tx);
        })
        .build(k)
        .key("settings-color-booleans");
    let toggle_switch = Switch::new(prefs.boolean_toggles)
        .label(t!("settings.grid.boolean_toggles"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.grid_prefs.prefs().boolean_toggles;
            s.settings_set_boolean_toggles(next, tx);
        })
        .build(k)
        .key("settings-boolean-toggles");
    let auto_paginate_switch = Switch::new(prefs.auto_paginate)
        .label(t!("settings.grid.auto_paginate"))
        .hide_label()
        .on_toggle_tx(|s: &mut AppState, tx: &mut Tx| {
            let next = !s.grid_prefs.prefs().auto_paginate;
            s.settings_set_auto_paginate(next, tx);
        })
        .build(k)
        .key("settings-auto-paginate");

    col()
        .key("settings-grid")
        .w_full()
        .gap(10.0)
        .child(switch_row(
            k,
            t!("settings.grid.lines"),
            t!("settings.grid.lines_help"),
            grid_lines_switch,
        ))
        .child(switch_row(
            k,
            t!("settings.grid.color_booleans"),
            t!("settings.grid.color_booleans_help"),
            color_switch,
        ))
        .child(switch_row(
            k,
            t!("settings.grid.boolean_toggles"),
            t!("settings.grid.boolean_toggles_help"),
            toggle_switch,
        ))
        .child(switch_row(
            k,
            t!("settings.grid.auto_paginate"),
            t!("settings.grid.auto_paginate_help"),
            auto_paginate_switch,
        ))
}

// ---------------------------------------------------------------------------
// MCP
// ---------------------------------------------------------------------------

fn status_dot(_k: &Kit, color: Color) -> El {
    el().size(7.0, 7.0).radius(3.5).fill(color).a11y_hidden()
}

fn mcp_pane(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let status = s.mcp_ui.status.as_ref();
    let enabled = status.is_some_and(|status| status.enabled);
    let busy = s.settings.mcp_busy;
    let mut root = col().key("settings-mcp").w_full().gap(14.0);

    let enable_switch = Switch::new(enabled)
        .label(t!("settings.mcp.allow"))
        .hide_label()
        .disabled(busy)
        .on_toggle(|s: &mut AppState| s.mcp_toggle_requested())
        .build(k)
        .key("settings-mcp-enabled");

    let status_line: El = match status {
        None => row()
            .key("settings-mcp-status")
            .role("status")
            .gap(6.0)
            .center_y()
            .child(
                text(t!("settings.mcp.status.reading").to_string())
                    .font(k.ty.text_small)
                    .color(t.text_muted),
            ),
        Some(status) if status.error.is_some() => row()
            .key("settings-mcp-status")
            .role("status")
            .gap(6.0)
            .items_start()
            .child(
                rune::icon(&ic::WARNING, 14.0)
                    .color(t.danger)
                    .shrink()
                    .a11y_hidden(),
            )
            .child(
                text(localize_error(status.error.as_deref().unwrap_or_default()).into_owned())
                    .font(k.ty.text_small)
                    .color(t.danger)
                    .wrap()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            ),
        Some(status) if !status.enabled => row().key("settings-mcp-status").role("status").child(
            text(t!("settings.mcp.status.disabled").to_string())
                .font(k.ty.text_small)
                .color(t.text_muted),
        ),
        Some(status) if status.listening => row()
            .key("settings-mcp-status")
            .role("status")
            .gap(8.0)
            .flex_wrap()
            .center_y()
            .child(
                row()
                    .gap(5.0)
                    .center_y()
                    .child(status_dot(
                        k,
                        if status.clients_connected > 0 {
                            t.success
                        } else {
                            t.text_faint
                        },
                    ))
                    .child(
                        text(t!("settings.mcp.status.listening").to_string())
                            .font(k.ty.text_small)
                            .color(t.text),
                    ),
            )
            .child(
                text(tn!(
                    "settings.mcp.clients_connected",
                    status.clients_connected
                ))
                .font(k.ty.text_small)
                .color(t.text_muted),
            ),
        Some(_) => row()
            .key("settings-mcp-status")
            .role("status")
            .gap(5.0)
            .center_y()
            .child(status_dot(k, t.warning))
            .child(
                text(t!("settings.mcp.status.not_listening").to_string())
                    .font(k.ty.text_small)
                    .color(t.warning),
            ),
    };

    let card_body = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(
            text(t!("settings.mcp.allow").to_string())
                .font(k.ty.ui)
                .color(t.text),
        )
        .child(
            text(t!("settings.mcp.allow_help").to_string())
                .font(k.ty.text_small)
                .color(t.text_faint)
                .wrap(),
        );
    let mut enable_card = col()
        .key("settings-mcp-enable-card")
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(
            row()
                .w_full()
                .gap(16.0)
                .items_start()
                .child(card_body)
                .child(col().shrink().pt(2.0).child(enable_switch)),
        );
    enable_card = enable_card.child(status_line);
    if let Some(error) = &s.mcp_ui.status_error {
        enable_card = enable_card.child(crate::ui::error_box::error_details(
            k,
            &crate::manager::DisplayError::from_message(error.clone()),
            "settings-mcp-status-error",
        ));
    }
    if let Some(error) = &s.settings.mcp_error {
        enable_card = enable_card.child(crate::ui::error_box::error_details(
            k,
            error,
            "settings-mcp-action-error",
        ));
    }
    root = root.child(enable_card);

    // Profile exposure
    let mut profiles_card = col()
        .key("settings-mcp-profiles")
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.mcp.shared_heading")))
        .child(body_text(k, t!("settings.mcp.shared_body")));
    if s.conn.profiles.is_empty() {
        profiles_card = profiles_card.child(
            text(t!("settings.profiles.empty").to_string())
                .key("settings-mcp-profiles-empty")
                .font(k.ty.text_small)
                .color(t.text_faint),
        );
    } else {
        let mut list = col().key("settings-mcp-profile-list").w_full().gap(6.0);
        for profile in &s.conn.profiles {
            let profile_id = profile.id;
            let exposed =
                status.is_some_and(|status| status.exposed_profile_ids.contains(&profile_id));
            let name = profile.name.clone();
            let switch = Switch::new(exposed)
                .label(tf!("settings.mcp.expose_a11y", name = name))
                .hide_label()
                .disabled(busy || status.is_none())
                .on_toggle(move |s: &mut AppState| {
                    let next = !s.mcp_ui.is_exposed(Some(profile_id));
                    s.mcp_set_profile_exposed(profile_id, next);
                })
                .build(k)
                .key(format!("settings-mcp-expose-{profile_id}"));
            let mut details = col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(
                            text(profile.name.clone())
                                .font(k.ty.ui)
                                .color(t.text)
                                .truncate(),
                        )
                        .child(if profile.read_only {
                            Badge::new("RO")
                                .variant(BadgeVariant::Subtle)
                                .build(k)
                                .help(t!("settings.profiles.read_only"))
                        } else {
                            Badge::new("RW")
                                .variant(BadgeVariant::Warning)
                                .build(k)
                                .help(t!("settings.profiles.read_write"))
                        }),
                )
                .child(
                    text(format!(
                        "{}@{}:{}/{}",
                        profile.username, profile.host, profile.port, profile.database
                    ))
                    .font(mono_style(k, 12.0))
                    .color(t.text_muted)
                    .truncate(),
                );
            if !profile.read_only {
                details = details.child(
                    text(t!("settings.mcp.still_read_only").to_string())
                        .font(k.ty.text_small)
                        .color(t.warning),
                );
            }
            list = list.child(
                row()
                    .key(format!("settings-mcp-profile-{profile_id}"))
                    .w_full()
                    .gap(10.0)
                    .center_y()
                    .radius(t.radius_sm)
                    .border(1.0, t.border)
                    .px(10.0)
                    .py(7.0)
                    .child(details)
                    .child(switch),
            );
        }
        profiles_card = profiles_card.child(list);
    }
    root = root.child(profiles_card);

    // Setup snippet
    let mut setup = col()
        .key("settings-mcp-setup")
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.mcp.setup_heading")))
        .child(body_text(k, t!("settings.mcp.setup_body")));
    let setups = status.map(resolve_mcp_setups).unwrap_or_default();
    if setups.is_empty() {
        if status.is_some() {
            setup = setup.child(
                text(t!("settings.mcp.snippet_enable").to_string())
                    .font(k.ty.text_small)
                    .color(t.text_faint),
            );
        } else {
            setup = setup.child(
                text(t!("settings.mcp.snippet_reading").to_string())
                    .font(k.ty.text_small)
                    .color(t.text_faint),
            );
        }
    } else {
        let selected_index = setups
            .iter()
            .position(|setup| setup.id == s.settings.mcp_setup_client)
            .unwrap_or(0);
        let selected = &setups[selected_index];
        let labels: Vec<String> = setups.iter().map(|setup| setup.name.clone()).collect();
        let ids: Vec<String> = setups.iter().map(|setup| setup.id.clone()).collect();
        let mut picker = SegmentedControl::new(&labels, Some(selected_index))
            .key("settings-mcp-client-select")
            .label(t!("settings.mcp.client_label"))
            .fit()
            .scrolls(true)
            .on_pick(move |s: &mut AppState, index: usize, tx: &mut Tx| {
                if let Some(id) = ids.get(index) {
                    s.mcp_select_setup_client(id, tx);
                }
            });
        for (index, item) in setups.iter().enumerate() {
            picker = picker.segment_key(index, format!("settings-mcp-client-{}", item.id));
        }
        let copied = s.settings.mcp_snippet_copied;
        setup = setup
            .child(row().w_full().shrink().child(picker.build(k)))
            .child(
                text(mcp_client_hint(selected))
                    .key("settings-mcp-client-hint")
                    .font(k.ty.text_small)
                    .color(t.text_muted)
                    .wrap(),
            )
            .child(
                row()
                    .w_full()
                    .center_y()
                    .justify_between()
                    .gap(8.0)
                    .child(
                        text(t!("settings.mcp.snippet_title").to_string())
                            .font(k.ty.text_small)
                            .color(t.text_faint),
                    )
                    .child(
                        Button::new(if copied {
                            t!("settings.copied")
                        } else {
                            t!("common.action.copy")
                        })
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .icon(if copied { &ic::CHECK } else { &ic::COPY })
                        .on_press(|s: &mut AppState, tx: &mut Tx| s.mcp_copy_config_snippet(tx))
                        .build(k)
                        .key("settings-mcp-copy"),
                    ),
            )
            .child(
                col()
                    .key("settings-mcp-snippet")
                    .w_full()
                    .max_h(170.0)
                    .min_h(0.0)
                    .shrink()
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .radius(t.radius_sm)
                    .border(1.0, t.border)
                    .fill(k.c.bg_base)
                    .px(10.0)
                    .py(8.0)
                    .child(
                        text(selected.snippet.clone())
                            .font(mono_style(k, 12.0))
                            .color(t.text)
                            .wrap()
                            .selectable(true),
                    ),
            );
    }
    let disconnect_disabled = busy || status.is_none() || !enabled;
    setup = setup.child(
        row()
            .w_full()
            .gap(10.0)
            .items_start()
            .child(
                Button::new(t!("settings.mcp.disconnect"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .disabled(disconnect_disabled)
                    .help(t!("settings.mcp.disconnect_help"))
                    .on_press(|s: &mut AppState| s.mcp_disconnect_clients())
                    .build(k)
                    .key("settings-mcp-disconnect"),
            )
            .child(
                col().grow(1.0).shrink().min_w(0.0).child(
                    text(t!("settings.mcp.disconnect_note").to_string())
                        .font(k.ty.text_small)
                        .color(t.text_faint)
                        .wrap(),
                ),
            ),
    );
    root = root.child(setup);

    // Activity log
    let recent: Vec<&app_core::dto::McpActivity> = s.mcp_ui.activity.iter().take(50).collect();
    let mut activity = col()
        .key("settings-mcp-activity")
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .gap(8.0)
                .child(micro(k, t!("settings.mcp.activity.heading")))
                .child({
                    let refreshing = s.settings.mcp_activity_loading;
                    let mut refresh_row = row().shrink().gap(6.0).center_y();
                    if refreshing {
                        refresh_row = refresh_row.child(
                            Spinner::new()
                                .size(k.text_size(11.0))
                                .color(t.icon_muted)
                                .build(k)
                                .key("settings-mcp-refreshing"),
                        );
                    }
                    refresh_row.child(
                        Button::new(if refreshing {
                            t!("settings.mcp.activity.refreshing")
                        } else {
                            t!("common.action.refresh")
                        })
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .icon(&ic::REFRESH)
                        .disabled(refreshing)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            s.mcp_refresh_activity();
                            tx.instant();
                        })
                        .build(k)
                        .key("settings-mcp-refresh"),
                    )
                }),
        );
    if recent.is_empty() {
        activity = activity.child(
            text(t!("settings.mcp.activity.empty").to_string())
                .key("settings-mcp-activity-empty")
                .font(k.ty.text_small)
                .color(t.text_muted),
        );
    } else {
        let mut table = col()
            .key("settings-mcp-activity-list")
            .w_full()
            .gap(0.0)
            .max_h(260.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .fill(k.c.bg_base);
        let header = row()
            .key("settings-mcp-activity-header")
            .w_full()
            .shrink()
            .px(8.0)
            .py(5.0)
            .gap(8.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
            .child(activity_cell(
                k,
                t!("settings.mcp.activity.time"),
                68.0,
                t.text_faint,
                true,
            ))
            .child(activity_cell(
                k,
                t!("settings.mcp.activity.tool"),
                108.0,
                t.text_faint,
                true,
            ))
            .child(activity_cell(
                k,
                t!("settings.mcp.activity.connection"),
                106.0,
                t.text_faint,
                true,
            ))
            .child(activity_cell(
                k,
                t!("settings.mcp.activity.status"),
                54.0,
                t.text_faint,
                true,
            ))
            .child(
                text("SQL".to_string())
                    .font(k.ty.text_small)
                    .color(t.text_faint)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            );
        table = table.child(header);
        for entry in recent {
            let mut line = row()
                .key(format!("settings-mcp-activity-{}", entry.id))
                .w_full()
                .shrink()
                .px(8.0)
                .py(5.0)
                .gap(8.0)
                .items_start()
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(
                    text(crate::mcp::format_time_of_day(entry.at))
                        .font(mono_style(k, 12.0))
                        .color(t.text_muted)
                        .w(68.0)
                        .shrink(),
                )
                .child(
                    text(entry.tool.clone())
                        .font(mono_style(k, 12.0))
                        .color(t.text)
                        .w(108.0)
                        .shrink()
                        .truncate(),
                )
                .child(
                    text(entry.connection_name.clone().unwrap_or_else(|| "—".into()))
                        .font(mono_style(k, 12.0))
                        .color(t.text_muted)
                        .w(106.0)
                        .shrink()
                        .truncate(),
                )
                .child(
                    row().w(54.0).shrink().child(
                        Badge::new(if entry.ok {
                            t!("settings.mcp.activity.ok")
                        } else {
                            t!("settings.mcp.activity.error")
                        })
                        .variant(if entry.ok {
                            BadgeVariant::Success
                        } else {
                            BadgeVariant::Danger
                        })
                        .build(k),
                    ),
                )
                .child(
                    text(
                        entry
                            .sql
                            .as_deref()
                            .map(|sql| one_line_preview(sql, 120))
                            .unwrap_or_else(|| "—".to_string()),
                    )
                    .font(mono_style(k, 12.0))
                    .color(t.text)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate()
                    .help(entry.sql.clone().unwrap_or_default()),
                );
            if let Some(message) = &entry.message {
                line = line.child(
                    text(one_line_preview(&localize_error(message), 80))
                        .font(k.ty.text_small)
                        .color(t.text_muted)
                        .max_w(130.0)
                        .shrink()
                        .truncate()
                        .help(localize_error(message).into_owned()),
                );
            }
            table = table.child(line);
        }
        activity = activity.child(table);
    }
    root = root.child(activity);
    root
}

fn activity_cell(k: &Kit, label: &str, width: f32, color: Color, _header: bool) -> El {
    text(label.to_string())
        .font(k.ty.text_small)
        .color(color)
        .w(width)
        .shrink()
}

// ---------------------------------------------------------------------------
// Backup tools
// ---------------------------------------------------------------------------

fn backup_tools_pane(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mut root = col().key("settings-backup-tools").w_full().gap(12.0);
    let tools_dir = s
        .settings
        .tools_status
        .as_ref()
        .and_then(|status| status.tools_dir.clone())
        .unwrap_or_else(|| t!("settings.tools.auto_detect").to_string());

    root = root.child(
        col()
            .key("settings-tools-info")
            .w_full()
            .gap(6.0)
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .fill(k.c.layer_01)
            .px(14.0)
            .py(12.0)
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .items_start()
                    .child(
                        text(t!("settings.tools.folder").to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text_muted),
                    )
                    .child(
                        text(tools_dir)
                            .key("settings-tools-dir")
                            .font(mono_style(k, 12.0))
                            .color(t.text)
                            .wrap()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0),
                    ),
            ),
    );

    if s.settings.tools_loading {
        root = root.child(
            row()
                .key("settings-tools-loading")
                .role("status")
                .gap(6.0)
                .center_y()
                .child(
                    Spinner::new()
                        .size(k.text_size(12.0))
                        .color(t.icon_muted)
                        .build(k),
                )
                .child(
                    text(t!("settings.tools.reading").to_string())
                        .font(k.ty.text_small)
                        .color(t.text_muted),
                ),
        );
    }
    if let Some(error) = &s.settings.tools_error {
        root = root.child(crate::ui::error_box::error_details(
            k,
            error,
            "settings-tools-error",
        ));
    }
    if let Some(status) = &s.settings.tools_status {
        let mut list = col().key("settings-tools-list").w_full().gap(6.0);
        for tool in BackupToolName::ALL {
            let info = tool.info(status);
            let mut detail = col().grow(1.0).shrink().min_w(0.0).gap(1.0);
            match info {
                Some(info) => {
                    detail = detail
                        .child(
                            text(info.path.clone())
                                .font(mono_style(k, 12.0))
                                .color(t.text_muted)
                                .wrap(),
                        )
                        .child(
                            text(tool_version_label(Some(info)))
                                .font(mono_style(k, 12.0))
                                .color(t.text_faint),
                        );
                }
                None => {
                    detail = detail.child(
                        text(t!("settings.tools.not_found").to_string())
                            .font(k.ty.ui_compact)
                            .color(t.warning),
                    );
                }
            }
            list = list.child(
                row()
                    .key(format!("settings-tool-{}", tool.key()))
                    .w_full()
                    .gap(10.0)
                    .items_start()
                    .radius(t.radius_sm)
                    .border(1.0, t.border)
                    .px(10.0)
                    .py(7.0)
                    .child(
                        text(tool.label().to_string())
                            .font(mono_style(k, 13.0))
                            .color(t.text)
                            .w(82.0)
                            .shrink(),
                    )
                    .child(detail),
            );
        }
        root = root.child(list);
    }

    let busy = s.settings.tools_busy;
    let reset_disabled = busy.is_some()
        || s.settings
            .tools_status
            .as_ref()
            .is_none_or(|status| status.tools_dir.is_none());
    root = root.child(
        row()
            .key("settings-tools-actions")
            .w_full()
            .gap(8.0)
            .flex_wrap()
            .child(
                Button::new(match busy {
                    Some(ToolsBusy::Pick) => t!("settings.tools.choosing"),
                    _ => t!("settings.tools.choose_folder"),
                })
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .icon(&ic::FOLDER)
                .disabled(busy.is_some())
                .help(t!("settings.tools.choose_folder_help"))
                .on_press(|s: &mut AppState, tx: &mut Tx| s.backup_tools_pick_dir(tx))
                .build(k)
                .key("settings-tools-choose"),
            )
            .child(
                Button::new(match busy {
                    Some(ToolsBusy::Reset) => t!("settings.tools.resetting"),
                    _ => t!("settings.tools.reset"),
                })
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .icon(&ic::REFRESH)
                .disabled(reset_disabled)
                .help(t!("settings.tools.reset_help"))
                .on_press(|s: &mut AppState| s.backup_tools_reset_dir())
                .build(k)
                .key("settings-tools-reset"),
            ),
    );
    root
}

// ---------------------------------------------------------------------------
// Debug tools (debug builds only)
// ---------------------------------------------------------------------------

#[cfg(debug_assertions)]
fn debug_pane(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let seeding = s.settings.debug_seeding;
    let selected_profile = s
        .settings
        .debug_profile_id
        .and_then(|id| s.conn.profile(id));
    let selected_blocked =
        selected_profile.is_some_and(|profile| profile.read_only || !supports_seed(profile.kind));
    let selected_is_mysql =
        selected_profile.is_some_and(|profile| profile.kind == db_core::DbKind::MySql);

    let mut card = col()
        .key("settings-debug-seed")
        .w_full()
        .gap(10.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(12.0)
        .child(micro(k, t!("settings.debug.seed_heading")))
        .child(body_text(k, t!("settings.debug.seed_body")));

    // Connection select
    let options: Vec<SelectOption> = s
        .conn
        .profiles
        .iter()
        .map(|profile| {
            let mut label = format!(
                "{} — {}@{}:{}/{}",
                profile.name, profile.username, profile.host, profile.port, profile.database
            );
            if profile.read_only {
                label.push_str(" (RO)");
            }
            let disabled = profile.read_only || !supports_seed(profile.kind);
            SelectOption::new(profile.id.to_string(), label).disabled(disabled)
        })
        .collect();
    let current = s.settings.debug_profile_id.map(|id| id.to_string());
    let option_kinds: Vec<(String, db_core::DbKind)> = s
        .conn
        .profiles
        .iter()
        .map(|profile| (profile.id.to_string(), profile.kind))
        .collect();
    let option_logo_color = t.icon_muted;
    let profile_select = Select::options("debug-seed-profile-select", &options)
        .label(t!("settings.debug.connection"))
        .appearance(SelectAppearance::Field)
        .width(360.0)
        .match_trigger_width()
        .current(current.as_deref())
        .option_leading(move |opt| {
            option_kinds
                .iter()
                .find(|(id, _)| id == opt.id)
                .map(|(_, kind)| kind_logo(*kind, KIND_LOGO_SIZE, option_logo_color))
        })
        .placeholder(t!("settings.debug.choose_connection"))
        .state(if seeding {
            State::Disabled
        } else {
            State::Rest
        })
        .open_state(&s.settings.debug_profile_select, |s: &mut AppState| {
            &mut s.settings.debug_profile_select
        })
        .on_choose(|s: &mut AppState, id: &str, _tx: &mut Tx| {
            s.debug_seed_select_profile(id);
        })
        .build(k, layer);
    card = card.child(labelled_field(
        k,
        t!("settings.debug.connection"),
        t!("settings.debug.connection_help").to_string(),
        profile_select,
    ));
    if let Some(profile) = selected_profile {
        let mut info = row()
            .key("debug-seed-profile-info")
            .w_full()
            .gap(6.0)
            .center_y()
            .child(
                text(format!(
                    "{}@{}:{}/{}",
                    profile.username, profile.host, profile.port, profile.database
                ))
                .font(mono_style(k, 12.0))
                .color(t.text_muted)
                .truncate(),
            )
            .child(kind_logo(profile.kind, KIND_LOGO_SIZE, t.icon_muted));
        if profile.read_only {
            info = info.child(
                Badge::new("RO")
                    .variant(BadgeVariant::Subtle)
                    .build(k)
                    .help(t!("settings.profiles.read_only")),
            );
        }
        card = card.child(info);
        if profile.read_only {
            card = card.child(
                text(t!("settings.debug.read_only_blocked").to_string())
                    .key("debug-seed-readonly-hint")
                    .font(k.ty.text_small)
                    .color(t.warning),
            );
        } else if !supports_seed(profile.kind) {
            card = card.child(
                text(tf!(
                    "settings.debug.unsupported_kind",
                    kind = profile.kind.label()
                ))
                .key("debug-seed-kind-hint")
                .font(k.ty.text_small)
                .color(t.warning)
                .wrap(),
            );
        }
    } else if s.conn.profiles.is_empty() {
        card = card.child(
            text(t!("settings.profiles.empty").to_string())
                .key("debug-seed-no-profiles")
                .font(k.ty.text_small)
                .color(t.text_faint),
        );
    }

    // Schema
    let schema_input = TextInput::new(&s.settings.debug_schema)
        .label(t!("settings.debug.schema"))
        .placeholder(SEED_DEFAULT_SCHEMA)
        .text_style(mono_style(k, MONO_SIZE))
        .width(Some(220.0))
        .height(32.0)
        .disabled(seeding)
        .on_edit(|s: &mut AppState| &mut s.settings.debug_schema)
        .on_change(|s: &mut AppState, _tx: &mut Tx| s.debug_seed_clear_status())
        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.debug_seed_request())
        .build(k)
        .key("debug-seed-schema");
    card = card.child(labelled_field(
        k,
        if selected_is_mysql {
            t!("settings.debug.database")
        } else {
            t!("settings.debug.schema")
        },
        if selected_is_mysql {
            tf!(
                "settings.debug.target_database_help",
                name = SEED_DEFAULT_SCHEMA
            )
        } else {
            tf!(
                "settings.debug.target_schema_help",
                name = SEED_DEFAULT_SCHEMA
            )
        },
        schema_input,
    ));

    // Rows + presets
    let rows_input = TextInput::new(&s.settings.debug_rows)
        .label(t!("settings.debug.rows_orders"))
        .placeholder(DEBUG_SEED_DEFAULT_ROWS.to_string())
        .text_style(mono_style(k, MONO_SIZE))
        .width(Some(150.0))
        .height(32.0)
        .disabled(seeding)
        .on_edit(|s: &mut AppState| &mut s.settings.debug_rows)
        .on_change(|s: &mut AppState, _tx: &mut Tx| s.debug_seed_clear_status())
        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.debug_seed_request())
        .build(k)
        .key("debug-seed-rows");
    let mut presets = row().key("debug-seed-presets").gap(6.0).center_y();
    for (label, value) in DEBUG_SEED_PRESETS {
        presets = presets.child(
            Button::new(label)
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .disabled(seeding)
                .help(tf!(
                    "settings.debug.preset_help",
                    count = format_integer(value as i64)
                ))
                .on_press(move |s: &mut AppState| s.debug_seed_set_preset(value))
                .build(k)
                .key(format!("debug-seed-preset-{label}")),
        );
    }
    let rows_control = row()
        .gap(8.0)
        .center_y()
        .shrink()
        .child(rows_input)
        .child(presets);
    card = card.child(labelled_field(
        k,
        t!("settings.debug.rows_orders"),
        tf!(
            "settings.debug.rows_help",
            max = format_integer(SEED_MAX_ROWS as i64)
        ),
        rows_control,
    ));

    // Drop checkbox
    let drop_title = if selected_is_mysql {
        t!("settings.debug.drop_database")
    } else {
        t!("settings.debug.drop_schema")
    };
    let drop_hint = if selected_is_mysql {
        t!("settings.debug.drop_database_help")
    } else {
        t!("settings.debug.drop_schema_help")
    };
    let drop_check = Checkbox::new(s.settings.debug_drop)
        .label(drop_title)
        .hide_label()
        .disabled(seeding)
        .on_toggle(|s: &mut AppState| s.debug_seed_toggle_drop())
        .build(k)
        .key("debug-seed-drop");
    card = card.child(
        row()
            .key("debug-seed-drop-row")
            .w_full()
            .gap(10.0)
            .items_start()
            .child(col().shrink().pt(1.0).child(drop_check))
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(drop_title.to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text),
                    )
                    .child(
                        text(drop_hint.to_string())
                            .font(k.ty.text_small)
                            .color(t.text_muted),
                    ),
            ),
    );

    // Actions
    let mut actions = row().key("debug-seed-actions").w_full().gap(8.0).center_y();
    if seeding {
        actions = actions.child(
            Spinner::new()
                .size(k.text_size(12.0))
                .color(t.icon_muted)
                .build(k)
                .key("debug-seed-spinner"),
        );
    }
    actions = actions.child(
        Button::new(if seeding {
            t!("settings.debug.seeding")
        } else {
            t!("settings.debug.seed")
        })
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Regular)
        .disabled(seeding || selected_blocked)
        .help(t!("settings.debug.seed_help"))
        .on_press(|s: &mut AppState| s.debug_seed_request())
        .build(k)
        .key("debug-seed-run"),
    );
    card = card.child(actions);

    if let Some(error) = &s.settings.debug_form_error {
        card = card.child(
            text(error.clone())
                .key("debug-seed-form-error")
                .role("alert")
                .w_full()
                .radius(t.radius_sm)
                .fill(k.c.danger.bg)
                .border(1.0, k.alpha(k.c.danger.fg, 0.5))
                .px(10.0)
                .py(7.0)
                .font(k.ty.ui_compact)
                .color(t.danger)
                .wrap(),
        );
    }
    if let Some(error) = &s.settings.debug_error {
        card = card.child(crate::ui::error_box::error_details(
            k,
            error,
            "debug-seed-error",
        ));
    }
    if let Some(result) = &s.settings.debug_result {
        let mut result_col = col().key("debug-seed-result").w_full().gap(8.0).child(
            row()
                .key("debug-seed-success")
                .role("status")
                .gap(6.0)
                .center_y()
                .child(rune::icon(&ic::CHECK, 14.0).color(t.success).a11y_hidden())
                .child(
                    text(tf!(
                        "settings.debug.seeded",
                        schema = result.schema,
                        ms = result.duration_ms
                    ))
                    .font(k.ty.ui_compact)
                    .color(t.success),
                ),
        );
        let mut table = col()
            .key("debug-seed-counts")
            .w_full()
            .gap(0.0)
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .fill(k.c.bg_base)
            .child(
                row()
                    .key("debug-seed-counts-header")
                    .w_full()
                    .shrink()
                    .px(8.0)
                    .py(5.0)
                    .gap(8.0)
                    .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                    .child(
                        text(t!("settings.debug.object").to_string())
                            .font(k.ty.text_small)
                            .color(t.text_faint)
                            .grow(1.0),
                    )
                    .child(
                        text(t!("settings.debug.rows").to_string())
                            .font(k.ty.text_small)
                            .color(t.text_faint),
                    ),
            );
        for (index, (name, count)) in result.counts.iter().enumerate() {
            table = table.child(
                row()
                    .key(format!("debug-seed-count-{index}"))
                    .w_full()
                    .shrink()
                    .px(8.0)
                    .py(4.0)
                    .gap(8.0)
                    .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                    .child(
                        text(name.clone())
                            .font(mono_style(k, 12.0))
                            .color(t.text)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(
                        text(format_integer(*count))
                            .font(mono_style(k, 12.0))
                            .color(t.text),
                    ),
            );
        }
        result_col = result_col.child(table);
        card = card.child(result_col);
    }
    col().key("settings-debug").w_full().gap(12.0).child(card)
}

#[cfg(debug_assertions)]
pub fn build_debug_seed_confirm(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let Some(options) = s.settings.debug_pending.as_ref() else {
        return;
    };
    let Some(profile) = s
        .settings
        .debug_profile_id
        .and_then(|id| s.conn.profile(id))
    else {
        return;
    };
    let info = |label: &str, value: String, mono: bool, key: &str| -> El {
        let style = if mono {
            mono_style(k, 12.0)
        } else {
            k.ty.ui_compact
        };
        row()
            .w_full()
            .gap(10.0)
            .items_start()
            .child(
                text(label.to_string())
                    .font(k.ty.text_small)
                    .color(t.text_faint)
                    .w(82.0)
                    .shrink(),
            )
            .child(
                text(value)
                    .key(key)
                    .font(style)
                    .color(t.text)
                    .wrap()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            )
    };
    let is_mysql = profile.kind == db_core::DbKind::MySql;
    let schema_label = if is_mysql {
        t!("settings.debug.database")
    } else {
        t!("settings.debug.schema")
    };
    let mut details = col()
        .key("debug-seed-confirm-details")
        .w_full()
        .gap(6.0)
        .child(info(
            t!("settings.debug.profile"),
            profile.name.clone(),
            false,
            "debug-seed-confirm-profile",
        ))
        .child(info(
            t!("settings.debug.connection"),
            format!(
                "{}@{}:{}/{}",
                profile.username, profile.host, profile.port, profile.database
            ),
            true,
            "debug-seed-confirm-connection",
        ))
        .child(info(
            schema_label,
            options.schema.clone(),
            true,
            "debug-seed-confirm-schema",
        ))
        .child(info(
            t!("settings.debug.rows"),
            format_integer(options.rows as i64),
            true,
            "debug-seed-confirm-rows",
        ));
    if options.drop {
        let danger_text = if is_mysql {
            tf!("settings.debug.will_drop_database", name = options.schema)
        } else {
            tf!("settings.debug.will_drop_schema", name = options.schema)
        };
        details = details.child(
            row()
                .key("debug-seed-confirm-danger")
                .role("alert")
                .w_full()
                .gap(7.0)
                .items_start()
                .child(
                    rune::icon(&ic::WARNING, 14.0)
                        .color(t.danger)
                        .shrink()
                        .a11y_hidden(),
                )
                .child(
                    text(danger_text)
                        .font(k.ty.ui_compact)
                        .color(t.danger)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        );
    }
    let body = col()
        .key("debug-seed-confirm-body")
        .w_full()
        .gap(10.0)
        .child(body_text(
            k,
            if is_mysql {
                t!("settings.debug.confirm_body_database")
            } else {
                t!("settings.debug.confirm_body_schema")
            },
        ))
        .child(details);
    let confirm_variant = if options.drop {
        ButtonVariant::Danger
    } else {
        ButtonVariant::Contrast
    };
    let footer = row()
        .key("debug-seed-confirm-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.debug_seed_confirm_cancelled())
                .build(k)
                .key("debug-seed-confirm-cancel"),
        )
        .child(
            Button::new(t!("settings.debug.confirm_accept"))
                .variant(confirm_variant)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.debug_seed_confirm_accepted())
                .build(k)
                .key("debug-seed-confirm-accept"),
        );
    let review_description = if is_mysql {
        t!("settings.debug.review_database")
    } else {
        t!("settings.debug.review_schema")
    };
    Dialog::new("debug-seed-confirm", t!("settings.debug.confirm_title"))
        .description(review_description)
        .open(true)
        .width(540.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .on_close(|s: &mut AppState| s.debug_seed_confirm_cancelled())
        .child(body)
        .footer(footer)
        .build(k, layer);
}

// ---------------------------------------------------------------------------
// MCP enable confirmation dialog
// ---------------------------------------------------------------------------

pub fn build_mcp_enable_confirm(_s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let body = col()
        .key("mcp-enable-body")
        .w_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_start()
                .child(
                    rune::icon(&ic::MCP, 16.0)
                        .color(t.accent)
                        .shrink()
                        .a11y_hidden(),
                )
                .child(
                    text(t!("settings.mcp.enable.intro").to_string())
                        .font(k.ty.body)
                        .color(t.text)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(bullet(k, t!("settings.mcp.enable.bullet_read_only")))
                .child(bullet(k, t!("settings.mcp.enable.bullet_tabs")))
                .child(bullet(k, t!("settings.mcp.enable.bullet_proposals"))),
        );
    let footer = row()
        .key("mcp-enable-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.mcp_confirm_enable_cancelled())
                .build(k)
                .key("mcp-enable-cancel"),
        )
        .child(
            Button::new(t!("settings.mcp.enable.accept"))
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.mcp_confirm_enable_accepted())
                .build(k)
                .key("mcp-enable-confirm"),
        );
    Dialog::new("mcp-enable", t!("settings.mcp.enable.title"))
        .description(t!("settings.mcp.enable.description"))
        .open(true)
        .width(560.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .on_close(|s: &mut AppState| s.mcp_confirm_enable_cancelled())
        .child(body)
        .footer(footer)
        .build(k, layer);
}

fn bullet(k: &Kit, value: &str) -> El {
    let t = Tokens::new(k);
    row()
        .w_full()
        .gap(7.0)
        .items_start()
        .child(text("•".to_string()).font(k.ty.body).color(t.text_faint))
        .child(
            text(value.to_string())
                .font(k.ty.ui_compact)
                .color(t.text_muted)
                .wrap()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}
