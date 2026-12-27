//! Shell layout: custom titlebar with tab strip, left sidebar in the chrome, the
//! inset rounded content panel, the bottom status bar and the modal dialogs.

mod backup;
mod connection_manager;
mod data_tab;
mod dialogs;
mod error_box;
mod logo;
mod mcp_panel;
mod result_grid;
mod saved_queries;
mod settings;
pub(crate) mod sidebar;
mod sql_tab;
mod statusbar;
mod structure_tab;
mod tab_content;
mod titlebar;
mod welcome;

use rune::{Cx, El, Span, col, el, row};
use rune_kit::Kit;

use crate::manager::db_kind_label;
use crate::state::AppState;
use crate::tokens::{PANEL_INSET, Tokens, db_kind_icon};

/// Text spans marking search matches, shared by the sidebar table filter and the
/// command palette. `ranges` are UTF-8 byte ranges into the displayed text.
fn match_spans(k: &Kit, t: &Tokens, ranges: impl IntoIterator<Item = (usize, usize)>) -> Vec<Span> {
    ranges
        .into_iter()
        .map(|(start, end)| Span {
            color: Some(t.accent),
            weight: Some(560.0),
            bg: Some(k.alpha(t.accent, if k.dark { 0.28 } else { 0.16 })),
            bg_pad: 1.0,
            ..Span::new(start, end)
        })
        .collect()
}

/// Root view for the Rune window.
pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    if let Some(message) = &s.test_view_panic {
        panic!("{message}");
    }
    let dark = s.prefs.theme.resolve(cx.system_dark());
    let k = rune_theme_opencode::kit(dark);
    let t = Tokens::new(k);
    if let Some(message) = &s.fatal_error {
        return fatal_view(message, k, &t);
    }
    let c = &k.c;
    cx.caption_color(if dark { c.white } else { c.black });

    let mut layer = Vec::new();
    let titlebar = titlebar::view(s, cx, k, &mut layer);

    let mut body = row().key("body").w_full().grow(1.0).min_h(0.0);
    let collapsed = s.prefs.sidebar_collapsed;
    if !collapsed {
        body = body
            .child(sidebar::view(s, k, &mut layer))
            .child(sidebar::resize_handle(s, k));
    }
    let panel_left = if collapsed { PANEL_INSET } else { 4.0 };
    let panel = sidebar::panel(s, k, panel_left, cx, &mut layer);
    body = body.child(panel);

    let statusbar = statusbar::view(s, k);

    let mut base = col()
        .key("shell")
        .w_full()
        .h_full()
        .fill(t.chrome)
        .child(titlebar);
    if let Some(error) = &s.conn.connect_error {
        let display = crate::manager::DisplayError::from_message(error.clone());
        base = base.child(
            row()
                .key("connect-error-banner")
                .w_full()
                .shrink()
                .gap(8.0)
                .items_start()
                .px(8.0)
                .py(6.0)
                .fill(t.chrome)
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(error_box::error_details(
                            k,
                            &display,
                            "connect-error-details",
                        )),
                )
                .child(
                    rune_kit::Button::new(t!("common.action.dismiss"))
                        .variant(rune_kit::ButtonVariant::GhostMuted)
                        .control_size(rune_kit::ControlSize::Small)
                        .on_press(|s: &mut AppState| s.clear_connect_error())
                        .build(k)
                        .key("connect-error-dismiss"),
                ),
        );
    }
    base = base.child(body).child(statusbar);

    // Host layer for portaled inline Data-grid editors (date/time calendar popovers).
    layer.push(
        el().key("cell-editor-overlay-host")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .overlay_target(crate::ui::result_grid::CELL_EDITOR_OVERLAY),
    );
    dialogs::build(s, k, &mut layer);
    rune_kit::root(base, layer)
}

/// Full-window fatal error panel (port of `FatalError` / `AppErrorBoundary` in
/// `src/App.tsx`): shown when startup fails (for example because the config
/// directory is not writable) instead of a blank window.
fn fatal_view(message: &str, k: &'static rune_kit::Kit, t: &Tokens) -> El {
    fatal_layout(t!("shell.fatal.startup_title"), message, k, t)
}

fn fatal_layout(title: &str, message: &str, k: &'static rune_kit::Kit, t: &Tokens) -> El {
    use rune::{ScrollSpec, TextStyle, col, text};
    col()
        .key("fatal-error")
        .role("alert")
        .w_full()
        .h_full()
        .min_h(0.0)
        .gap(12.0)
        .padding(24.0)
        .fill(t.panel)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text(title.to_string())
                .key("fatal-error-title")
                .font(TextStyle {
                    size: k.text_size(16.0),
                    weight: 600.0,
                    line_height: k.text_size(22.0),
                    ..k.ty.body_medium
                })
                .color(t.danger),
        )
        .child(
            text(t!("shell.fatal.body").to_string())
                .font(k.ty.body)
                .color(t.text_muted)
                .wrap(),
        )
        .child(
            col()
                .key("fatal-error-details")
                .w_full()
                .max_w(820.0)
                .radius(t.radius_sm)
                .border(1.0, t.border)
                .fill(t.chrome)
                .px(12.0)
                .py(10.0)
                .child(
                    text(message.to_string())
                        .key("fatal-error-message")
                        .font(TextStyle {
                            size: k.text_size(13.0),
                            line_height: k.text_size(19.0),
                            ..k.ty.mono
                        })
                        .color(t.text)
                        .wrap()
                        .selectable(true),
                ),
        )
}

/// Rune `App::recover_panics_with` fallback: the fatal error panel with a
/// Reload button that clears the recovery latch (`Tx::recover_panic`).
pub fn panic_view(s: &AppState, report: &rune::PanicReport, cx: &mut Cx<AppState>) -> El {
    let dark = s.prefs.theme.resolve(cx.system_dark());
    let k = rune_theme_opencode::kit(dark);
    let t = Tokens::new(k);
    let details = report.details();
    fatal_layout(t!("shell.fatal.panic_title"), &details, k, &t).child(
        rune_kit::Button::new(t!("shell.fatal.reload"))
            .variant(rune_kit::ButtonVariant::Contrast)
            .control_size(rune_kit::ControlSize::Large)
            .on_press(rune::TxHandler::any(|tx: &mut rune::Tx| {
                tx.recover_panic();
            }))
            .build(k)
            .key("fatal-reload"),
    )
}

/// Small vertical divider used in the status bar.
pub(crate) fn status_divider(t: &Tokens) -> El {
    rune::el()
        .size(1.0, 12.0)
        .shrink()
        .fill(t.border)
        .a11y_hidden()
}

/// Edge length of a database logo in points.
pub(crate) const KIND_LOGO_SIZE: f32 = 14.0;

/// Database engine logo, named (accessibly and in its tooltip) after the engine.
pub(crate) fn kind_logo(kind: db_core::DbKind, size: f32, color: rune::Color) -> El {
    let name = db_kind_label(kind);
    rune::icon(db_kind_icon(kind), size)
        .color(color)
        .label(name)
        .help(name)
}

/// Comma-separated system schemas shown in the UI for a database kind.
///
/// PostgreSQL exposes `pg_catalog`/`information_schema`; MySQL/MariaDB treats
/// its system schemas as the `information_schema`, `mysql`,
/// `performance_schema` and `sys` databases.
pub(crate) fn system_schema_label(kind: db_core::DbKind) -> &'static str {
    match kind {
        db_core::DbKind::MySql => "information_schema, mysql, performance_schema, sys",
        _ => "pg_catalog, information_schema",
    }
}

/// Tooltip for the catalog row estimate, per database kind.
pub(crate) fn row_estimate_help(kind: db_core::DbKind) -> &'static str {
    match kind {
        db_core::DbKind::MySql => t!("shell.row_estimate.mysql_help"),
        db_core::DbKind::Postgres => t!("shell.row_estimate.postgres_help"),
        _ => t!("shell.row_estimate.generic_help"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_schema_labels_follow_the_database_kind() {
        assert_eq!(
            system_schema_label(db_core::DbKind::Postgres),
            "pg_catalog, information_schema"
        );
        let mysql = system_schema_label(db_core::DbKind::MySql);
        for name in ["information_schema", "mysql", "performance_schema", "sys"] {
            assert!(mysql.contains(name), "missing {name} in {mysql}");
        }
        assert!(!mysql.contains("pg_catalog"));
    }

    #[test]
    fn row_estimate_help_names_each_catalog() {
        assert!(row_estimate_help(db_core::DbKind::Postgres).contains("reltuples"));
        assert!(row_estimate_help(db_core::DbKind::MySql).contains("TABLE_ROWS"));
    }
}
