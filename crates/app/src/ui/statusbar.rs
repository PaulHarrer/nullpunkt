//! Thin status bar at the bottom of the window chrome (port of
//! `src/components/layout/StatusBar.tsx`): session info, access-mode toggle,
//! server version, round-trip latency, query/row stats, app version, settings
//! gear and the theme toggle.

use db_core::AccessMode;
use rune::{El, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit};
use rune_theme_opencode::icons as ic;

use crate::state::{AppState, DialogId};
use crate::theme::ThemeMode;
use crate::tokens::{MOON, STATUS_BAR_HEIGHT, SUN, Tokens, format_compact, format_ms};
use crate::ui::{KIND_LOGO_SIZE, kind_logo, status_divider};

pub fn view(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mut bar = row()
        .key("statusbar-row")
        .w_full()
        .h(STATUS_BAR_HEIGHT)
        .px(8.0)
        .gap(8.0)
        .center_y();

    if let Some(session) = s.active_session() {
        bar = bar
            .child(
                Button::new(session.profile_name.clone())
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .leading(kind_logo(session.kind, KIND_LOGO_SIZE, t.accent))
                    .help(tf!(
                        "shell.statusbar.session_help",
                        user = session.server_info.user,
                        database = session.server_info.database,
                        profile = session.profile_name
                    ))
                    .on_press(|s: &mut AppState| s.open_dialog(DialogId::ConnectionManager))
                    .build(k)
                    .key("statusbar-session"),
            )
            .child(status_divider(&t));

        let read_only = session.access_mode == AccessMode::ReadOnly;
        let access_help = if read_only {
            t!("shell.statusbar.read_only_help")
        } else {
            t!("shell.statusbar.read_write_help")
        };
        bar = bar.child(
            Button::new(if read_only {
                t!("shell.statusbar.read_only")
            } else {
                t!("shell.statusbar.read_write")
            })
            .variant(if read_only {
                ButtonVariant::Outline
            } else {
                ButtonVariant::Warning
            })
            .control_size(ControlSize::Small)
            .disabled(s.conn.access_pending)
            .help(access_help)
            .on_press(|s: &mut AppState| s.toggle_access_mode())
            .build(k)
            .key("statusbar-access"),
        );
        if let Some(error) = &s.conn.access_error {
            bar = bar.child(
                text(error.clone())
                    .key("statusbar-access-error")
                    .font(k.ty.text_xsmall)
                    .color(t.danger)
                    .truncate()
                    .max_w(200.0),
            );
        }
        bar = bar
            .child(status_divider(&t))
            .child(
                text(format!("v{}", session.server_info.version))
                    .key("statusbar-server-version")
                    .font(t.numeric)
                    .color(t.text_muted)
                    .help(t!("shell.statusbar.server_version_help")),
            )
            .child(status_divider(&t));

        let dot_color = if s.ping_failed {
            t.danger
        } else {
            match s.last_ping {
                Some(ms) if ms < 50.0 => t.success,
                Some(ms) if ms < 200.0 => t.warning,
                Some(_) => t.danger,
                None => t.icon_faint,
            }
        };
        bar = bar
            .child(
                row()
                    .key("statusbar-latency")
                    .shrink()
                    .gap(6.0)
                    .center_y()
                    .help(t!("shell.statusbar.latency_help"))
                    .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                    .child(
                        text(format_ms(s.last_ping))
                            .font(t.numeric)
                            .color(t.text_muted),
                    ),
            )
            .child(status_divider(&t));
        let stats = s.active_tab().and_then(|tab| tab.stats);
        let query_label = match stats.and_then(|stats| stats.elapsed_ms) {
            Some(ms) => tf!("shell.statusbar.query", time = format_ms(Some(ms))),
            None => t!("shell.statusbar.query_none").to_string(),
        };
        bar = bar
            .child(
                text(query_label)
                    .key("statusbar-query")
                    .font(t.numeric)
                    .color(t.text_muted)
                    .help(t!("shell.statusbar.query_help")),
            )
            .child(status_divider(&t));
        let (rows_label, rows_help) = match stats {
            Some(stats) => {
                let label = match stats.rows {
                    Some(rows) => {
                        let count = crate::tokens::format_integer(rows as i64);
                        if stats.has_more {
                            tf!("shell.statusbar.rows_more", count = count)
                        } else {
                            tf!("shell.statusbar.rows", count = count)
                        }
                    }
                    None => t!("shell.statusbar.rows_none").to_string(),
                };
                let help = if stats.has_more {
                    t!("shell.statusbar.rows_more_help")
                } else {
                    t!("shell.statusbar.rows_help")
                };
                (label, help)
            }
            None => {
                let label = match s.active_tab() {
                    Some(tab) => match tab.row_count {
                        Some(rows) => {
                            tf!("shell.statusbar.rows", count = format_compact(Some(rows)))
                        }
                        None => t!("shell.statusbar.rows_none").to_string(),
                    },
                    None => t!("shell.statusbar.rows_none").to_string(),
                };
                let help = if s.active_tab().is_some() {
                    t!("shell.statusbar.rows_estimate_help")
                } else {
                    t!("shell.statusbar.rows_help")
                };
                (label, help)
            }
        };
        bar = bar.child(
            text(rows_label)
                .key("statusbar-rows")
                .font(t.numeric)
                .color(t.text_muted)
                .help(rows_help),
        );
    } else {
        bar = bar.child(
            Button::new(t!("shell.statusbar.no_connection"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .help(t!("shell.statusbar.open_manager_help"))
                .on_press(|s: &mut AppState| s.open_dialog(DialogId::ConnectionManager))
                .build(k)
                .key("statusbar-no-connection"),
        );
    }

    bar = bar.child(el().grow(1.0));

    if let Some(status) = &s.mcp_ui.status
        && status.enabled
    {
        let has_error = status.error.is_some();
        let clients = status.clients_connected;
        let dot_color = if has_error {
            t.danger
        } else if clients > 0 {
            t.success
        } else {
            t.text_faint
        };
        let detail = if has_error {
            tf!(
                "shell.statusbar.mcp_error",
                error = status.error.clone().unwrap_or_default()
            )
        } else if status.listening {
            if clients > 0 {
                tn!("shell.statusbar.mcp_clients", clients)
            } else {
                t!("shell.statusbar.mcp_no_clients").to_string()
            }
        } else {
            t!("shell.statusbar.mcp_not_listening").to_string()
        };
        bar = bar.child(status_divider(&t)).child(
            row()
                .key("statusbar-mcp")
                .shrink()
                .h(20.0)
                .px(5.0)
                .gap(5.0)
                .center_y()
                .radius(t.radius_sm)
                .role("button")
                .label(tf!("shell.statusbar.mcp_a11y", detail = detail))
                .help(tf!("shell.statusbar.mcp_help", detail = detail))
                .cursor(rune::Cursor::Pointer)
                .focusable(true)
                .hover_fill(t.hover)
                .on_press(|s: &mut AppState| {
                    s.open_settings(Some(crate::settings::SettingsSection::Mcp))
                })
                .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                .child(text("MCP".to_string()).font(t.numeric).color(t.text_muted)),
        );
    }

    if let Some(info) = &s.app_info {
        bar = bar.child(
            text(format!("v{}", info.version))
                .key("statusbar-app-version")
                .font(k.ty.text_small)
                .color(t.text_faint),
        );
    }
    bar = bar
        .child(
            IconButton::new(&ic::SETTINGS_GEAR)
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::GhostMuted)
                .label(t!("shell.statusbar.settings_a11y"))
                .help(t!("shell.statusbar.settings_help"))
                .on_press(|s: &mut AppState| s.open_dialog(DialogId::Settings))
                .build(k)
                .key("statusbar-settings"),
        )
        .child({
            let theme_icon = match s.prefs.theme {
                ThemeMode::System => &ic::MONITOR,
                ThemeMode::Dark => &MOON,
                ThemeMode::Light => &SUN,
            };
            Button::new(s.prefs.theme.label())
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .icon(theme_icon)
                .help(tf!(
                    "shell.statusbar.theme_help",
                    theme = s.prefs.theme.label()
                ))
                .on_press(|s: &mut AppState, tx: &mut rune::Tx| s.cycle_theme(tx))
                .build(k)
                .key("statusbar-theme")
        });

    col()
        .key("statusbar")
        .w_full()
        .shrink()
        .fill(t.chrome)
        .child(el().w_full().h(1.0).fill(t.border).a11y_hidden())
        .child(bar)
}
