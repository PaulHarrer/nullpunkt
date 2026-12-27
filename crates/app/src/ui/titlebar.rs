//! Custom titlebar: the app logo, then leading ghost icon buttons (sidebar toggle, connection
//! manager, command palette), the document tab strip (a tab with enough room
//! leads with its connection's tab label as a chip, if the profile has one) with a `+` new-SQL-tab button, and
//! the trailing self-update button (only while an update is staged). On Windows Rune draws the native-looking caption buttons over the
//! trailing edge (`App::titlebar`); `WindowTitlebar::from_insets` keeps clear of
//! them using `Cx::chrome_insets`, so trailing content sits directly left of
//! the caption buttons and the tab strip shrinks to make room.

use db_core::TabColor;
use rune::{Cx, Tx};
use rune_kit::shell::{TabDensity, TabItem, TabOrientation, TabStrip, TearOutSpec, WindowTitlebar};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonSkin, ButtonVariant, ControlSize, IconButton,
    IconButtonVariant, Kit, Menu, MenuItem,
};
use rune_theme_opencode::icons as ic;

use crate::state::{AppState, DialogId, TabMenu};
use crate::tabs::{Tab, TabKind};
use crate::tokens::{TABLE, tab_color_style, table_kind_icon};
use crate::ui::logo;
use crate::updates::UpdateStatus;

const LOGO_SIZE: f32 = 20.0;
/// Widest the connection chip on a tab grows before its label truncates.
const CHIP_MAX_WIDTH: f32 = 72.0;
/// Tabs narrower than this drop the chip, so the title stays readable.
const CHIP_MIN_TAB_WIDTH: f32 = 140.0;
/// The toolkit's title end fade.
const TITLE_FADE: f32 = 16.0;

fn tab_icon(s: &AppState, tab: &Tab) -> &'static rune::Icon {
    if tab.kind == TabKind::Sql {
        return &ic::TERMINAL;
    }
    if let Some(table) = &tab.table
        && let Some(info) = s
            .explorer
            .tables
            .iter()
            .find(|entry| entry.schema == table.schema && entry.name == table.name)
    {
        return table_kind_icon(info.kind);
    }
    if tab.kind == TabKind::Structure {
        &ic::CODE_LINES
    } else {
        &TABLE
    }
}

/// Optional connection chip and title, laid over a full-width tab between its icon and
/// its close button. The strip draws no title of its own, so this replaces it.
/// It has no handlers: presses reach the tab underneath.
fn tab_heading(
    tab_id: &str,
    title: &str,
    chip: Option<&str>,
    color: Option<TabColor>,
    active: bool,
    k: &'static Kit,
) -> rune::El {
    // The toolkit's tab title style: 13 pt medium without tracking.
    let font = rune::TextStyle {
        weight: k.ty.ui_medium.weight,
        tracking: 0.0,
        ..k.ty.ui_compact
    };
    let ink = if active {
        k.c.text_base
    } else {
        k.c.text_faint
    };
    let badge = chip.map(|chip| {
        let mut badge = Badge::new(chip).variant(BadgeVariant::Neutral).truncate();
        if let Some(color) = color {
            let style = tab_color_style(color, k.dark);
            badge = badge.colors(style.fill, style.ink, Some(style.border));
        }
        badge
            .build(k)
            .key(format!("tab-label-{tab_id}"))
            .shrink()
            .min_w(0.0)
            .max_w(k.text_size(CHIP_MAX_WIDTH))
    });
    let title = rune::text(title)
        .key(format!("tab-title-{tab_id}"))
        .font(font)
        .color(ink)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .truncate_fade_width(k.text_size(TITLE_FADE) / font.size);
    let heading = rune::row()
        .key(format!("tab-heading-{tab_id}"))
        // Past the pill padding, the icon and its gap; short of the close slot.
        .pin(
            Some(6.0 + k.text_size(16.0) + 6.0),
            Some(0.0),
            Some(4.0 + k.text_size(20.0)),
            Some(0.0),
        )
        .gap(6.0)
        .center_y()
        .clip_x()
        // The tab's own accessible label names both.
        .a11y_hidden();
    match badge {
        Some(badge) => heading.child(badge),
        None => heading,
    }
    .child(title)
}

pub fn view(
    s: &AppState,
    cx: &mut Cx<AppState>,
    k: &'static Kit,
    layer: &mut Vec<rune::El>,
) -> rune::El {
    let leading = rune::row()
        .key("titlebar-leading")
        .gap(2.0)
        .center_y()
        .child(
            logo::view(LOGO_SIZE, cx.env().scale)
                .key("titlebar-logo")
                .mx(6.0),
        )
        .child(
            IconButton::new(&ic::SIDEBAR)
                .control_size(ControlSize::Large)
                .variant(IconButtonVariant::GhostMuted)
                .label(t!("shell.titlebar.toggle_sidebar"))
                .help(t!("shell.titlebar.toggle_sidebar"))
                .pressed(!s.prefs.sidebar_collapsed)
                .on_press(|s: &mut AppState| s.toggle_sidebar())
                .build(k)
                .key("toggle-sidebar"),
        )
        .child(
            IconButton::new(&ic::SERVER)
                .control_size(ControlSize::Large)
                .variant(IconButtonVariant::GhostMuted)
                .label(t!("shell.titlebar.connections_a11y"))
                .help(t!("shell.titlebar.connections_help"))
                .on_press(|s: &mut AppState| s.open_dialog(DialogId::ConnectionManager))
                .build(k)
                .key("open-connections"),
        )
        .child(
            IconButton::new(&ic::MAGNIFYING_GLASS)
                .control_size(ControlSize::Large)
                .variant(IconButtonVariant::GhostMuted)
                .label(t!("shell.titlebar.palette_a11y"))
                .help(t!("shell.titlebar.palette_help"))
                .on_press(|s: &mut AppState| s.toggle_palette())
                .build(k)
                .key("open-palette"),
        );

    let session = s.active_session_id();
    let tabs = s.active_tabs();
    let active_id = s.active_tab_id().map(str::to_owned);
    // Every tab in the strip belongs to the active session.
    let chip = session.and_then(|id| s.conn.tab_label(id));
    let color = session.and_then(|id| s.conn.tab_color(id));
    let connection = session
        .and_then(|id| s.conn.connection_name(id))
        .unwrap_or_default();
    let strip_width = cx.layout_size("doc-tabs").map(|size| size[0]);
    // Tabs share the strip equally.
    let chip_fits = strip_width
        .is_none_or(|width| width >= tabs.len() as f32 * k.text_size(CHIP_MIN_TAB_WIDTH));
    let items: Vec<TabItem<'_, AppState>> = tabs
        .iter()
        .map(|tab| {
            let id = tab.id.as_str();
            let title = tab.title.as_str();
            let active = active_id.as_deref() == Some(id);
            // No strip title: the heading below draws the chip before it.
            let sql = tab.kind == TabKind::Sql;
            let menu_open = s.tab_menu.as_ref().is_some_and(|menu| menu.tab_id == id);
            TabItem::new(id, "")
                .icon(tab_icon(s, tab))
                .closable(true)
                .marked(menu_open)
                .help(format!("{title} · {connection}"))
                .decorate(move |slot, density| {
                    let slot = slot.label(match chip {
                        Some(chip) => format!("{title}, {chip}"),
                        None => title.to_owned(),
                    });
                    let slot = if sql {
                        let tab_id = id.to_owned();
                        slot.on_secondary_press(move |s: &mut AppState, point, tx: &mut Tx| {
                            s.tab_menu = Some(TabMenu {
                                tab_id: tab_id.clone(),
                                point,
                            });
                            tx.instant();
                        })
                    } else {
                        slot
                    };
                    if density == TabDensity::Full {
                        let chip = chip.filter(|_| chip_fits);
                        slot.child(tab_heading(id, title, chip, color, active, k))
                    } else {
                        slot
                    }
                })
        })
        .collect();

    let plus = IconButton::new(&ic::PLUS)
        .control_size(ControlSize::Large)
        .variant(IconButtonVariant::GhostMuted)
        .label(t!("shell.titlebar.new_sql_tab"))
        .help(t!("shell.titlebar.new_sql_tab"))
        .disabled(session.is_none())
        .on_press(|s: &mut AppState| {
            s.new_sql_tab_active();
        })
        .build(k)
        .key("new-tab");

    let strip = TabStrip::new("doc-tabs", TabOrientation::Horizontal)
        .tabs(items)
        .active(active_id.as_deref())
        .viewport_width(strip_width)
        .drag_state(&s.tabs.drag, |s: &mut AppState| &mut s.tabs.drag)
        .tear_out(None::<TearOutSpec>)
        .close_icon(&ic::XMARK_SMALL)
        .trailing_action(plus)
        .on_select(|s: &mut AppState, id: &str, _tx| s.select_tab(id))
        .on_close(|s: &mut AppState, id: &str, _tx| s.close_tab(id))
        .on_double_click(|s: &mut AppState, id: &str, _tx| s.open_rename_tab(id))
        .on_reorder(|s: &mut AppState, reorder, _tx| {
            s.reorder_tabs(reorder.from, reorder.to);
        })
        .build_layered(k, layer);

    tab_menu(s, k, layer);

    let mut titlebar = WindowTitlebar::from_insets(cx.chrome_insets())
        .leading(leading)
        .tabs(strip);
    if let Some(update) = update_button(s, k) {
        titlebar = titlebar.trailing(update);
    }
    titlebar.build(k)
}

/// Mount the open right-click menu of a SQL tab.
fn tab_menu(s: &AppState, k: &'static Kit, layer: &mut Vec<rune::El>) {
    let Some(menu) = &s.tab_menu else {
        return;
    };
    let Some(tab) = s.active_tabs().iter().find(|tab| tab.id == menu.tab_id) else {
        return;
    };
    let rename_id = tab.id.clone();
    let save_id = tab.id.clone();
    Menu::new("tab-menu")
        .label(t!("shell.tab_menu.label_a11y"))
        .open(true)
        .at(menu.point.x, menu.point.y)
        .focus_return(format!("t-{}", tab.id))
        .item(
            MenuItem::new(t!("shell.tab_menu.rename"))
                .key("tab-rename")
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.open_rename_tab(&rename_id);
                    tx.instant();
                }),
        )
        .item(
            MenuItem::new(t!("shell.tab_menu.save_query"))
                .key("tab-save")
                .disabled(s.query_text(tab).trim().is_empty())
                .on_select_tx(move |s: &mut AppState, tx: &mut Tx| {
                    s.tab_menu = None;
                    s.select_tab(&save_id);
                    s.save_query(&save_id);
                    tx.instant();
                }),
        )
        .on_close(|s: &mut AppState| s.tab_menu = None)
        .build_overlay(k, layer);
}

/// Trailing self-update button: shown only when a verified update is staged
/// (`UpdateStatus::Ready`) or being installed (`UpdateStatus::Installing`,
/// disabled). Sits at the trailing end of the titlebar, directly left of the
/// native caption buttons inside the trailing inset boundary.
fn update_button(s: &AppState, k: &Kit) -> Option<rune::El> {
    let (visible, accessible, help, disabled) = match &s.update {
        UpdateStatus::Ready { version } => (
            t!("shell.update.button").to_owned(),
            tf!("shell.update.restart_help", version = version),
            tf!("shell.update.restart_help", version = version),
            false,
        ),
        UpdateStatus::Installing { version } => (
            t!("shell.update.restarting").to_owned(),
            tf!("shell.update.restarting_help", version = version),
            tf!("shell.update.restarting_help", version = version),
            true,
        ),
        _ => return None,
    };

    // Dark-blue (accent) filled button from theme tokens: `bg_accent` is the
    // strong blue in both light and dark themes; ink is opaque white; hover and
    // pressed use themed white/black overlay alphas composited over the blue.
    let blue = k.c.bg_accent;
    let skin = ButtonSkin::for_variant(k, ButtonVariant::Contrast)
        .fill(blue)
        .sheen(None)
        .shadows(Vec::new())
        .ink(k.c.white)
        .icon(k.c.white)
        .hover(k.light_on(0.14, blue))
        .pressed(k.dark_a(0.18))
        .disabled_opacity(0.55);

    let mut button = Button::new(accessible)
        .control_size(ControlSize::Regular)
        .icon(&ic::DOWNLOAD)
        .skin(skin)
        .help(help)
        .disabled(disabled)
        .label_with(move |font, ink| {
            rune::text(visible)
                .key("label")
                .font(font)
                .color(ink)
                .a11y_hidden()
        });
    if !disabled {
        button = button.on_press(|s: &mut AppState, tx: &mut Tx| s.restart_to_update(tx));
    }
    Some(button.build(k).key("update-button"))
}
