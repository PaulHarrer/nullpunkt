//! Modal dialogs: command palette (rune-kit `Dialog` + `TextInput` +
//! embedded `PopupList`); the Settings and Backup/Restore dialogs and the
//! connection manager live in their own modules. Every dialog is on the app's
//! dialog stack so Escape closes the top-most one.

use rune::{El, KeyEvent, Tx, col, el, rich, row, text};
use rune_kit::{Dialog, Keybind, Kit, PopupItem, PopupList, TextInput};

use crate::explorer::highlight_ranges;
use crate::palette::{self, PaletteItem};
use crate::state::{AppState, DialogId};
use crate::tokens::Tokens;

pub fn build(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    for id in s.dialogs.iter() {
        match id {
            DialogId::Palette => build_palette(s, k, layer),
            DialogId::Settings => super::settings::build(s, k, layer),
            DialogId::McpEnableConfirm => {
                super::settings::build_mcp_enable_confirm(s, k, layer);
            }
            #[cfg(debug_assertions)]
            DialogId::DebugSeedConfirm => {
                super::settings::build_debug_seed_confirm(s, k, layer);
            }
            DialogId::ConnectionManager => {
                super::connection_manager::build_manager(s, k, layer);
            }
            DialogId::ConfirmDiscard => {
                super::connection_manager::build_confirm_discard(s, k, layer);
            }
            DialogId::ConfirmWrites => {
                super::connection_manager::build_confirm_writes(s, k, layer);
            }
            DialogId::ConfirmDelete => {
                super::connection_manager::build_confirm_delete(s, k, layer);
            }
            DialogId::SqlDanger => {
                super::sql_tab::build_danger_dialog(s, k, layer);
            }
            DialogId::Backup => super::backup::build(s, k, layer),
            DialogId::BackupRestoreConfirm => {
                super::backup::build_restore_confirm(s, k, layer);
            }
            DialogId::QueryName => super::saved_queries::build_name(s, k, layer),
            DialogId::SavedQueries => super::saved_queries::build_list(s, k, layer),
            DialogId::ConfirmDeleteQuery => {
                super::saved_queries::build_confirm_delete(s, k, layer);
            }
        }
    }
}

/// Palette row text with the matches of `query` highlighted. A match in the detail
/// moves the detail into the custom label, because `PopupItem::description` only
/// takes plain text; the accessible name then carries both.
fn palette_row(item: &PaletteItem, query: &str, k: &Kit, t: &Tokens) -> PopupItem {
    let spans = |text: &str| super::match_spans(k, t, highlight_ranges(text, query));
    let label_spans = spans(&item.label);
    let detail = item.detail.as_deref().unwrap_or_default();
    let detail_spans = spans(detail);
    if label_spans.is_empty() && detail_spans.is_empty() {
        return PopupItem::new(item.id.clone(), item.label.clone()).description(detail);
    }
    let label = rich(item.label.clone(), label_spans)
        .key("label")
        .font(k.ty.ui_compact)
        .color(k.c.text_base)
        .truncate();
    if detail_spans.is_empty() {
        return PopupItem::new(item.id.clone(), item.label.clone())
            .label_with(label)
            .description(detail);
    }
    PopupItem::new(item.id.clone(), format!("{}, {detail}", item.label)).label_with(
        row()
            .min_w(0.0)
            .gap(8.0)
            .center_y()
            .child(label.shrink())
            .child(
                rich(detail.to_string(), detail_spans)
                    .key("description")
                    .font(k.ty.ui_compact)
                    .color(k.c.text_weak)
                    .grow(1.0)
                    .shrink()
                    .truncate(),
            ),
    )
}

fn build_palette(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = crate::tokens::Tokens::new(k);

    let mut field = TextInput::new(&s.palette.query)
        .width(None)
        .height(36.0)
        .plain()
        .leading_icon(k.glyph.search)
        .placeholder(t!("shell.palette.search_placeholder"))
        .label(t!("shell.palette.search_a11y"))
        .autofocus()
        .on_edit(|s: &mut AppState| &mut s.palette.query)
        .on_change(|s: &mut AppState, _tx: &mut Tx| {
            s.palette.active = 0;
        })
        .on_key(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            crate::state::palette_key(s, ev, tx)
        });
    if !s.palette.query.text.is_empty() {
        field = field
            .clear_button()
            .clear_button_label(t!("shell.palette.search_clear_a11y"))
            .on_action(|s: &mut AppState, tx: &mut Tx| {
                s.palette.query.replace_text("");
                s.palette.active = 0;
                tx.focus("palette-search-field", false);
                tx.instant();
            });
    }
    let field = field
        .build(k)
        .key("palette-search-field")
        .shrink()
        .min_w(0.0);

    let search = row()
        .key("palette-search")
        .w_full()
        .h(40.0)
        .shrink()
        .radius(t.radius_lg)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .px(6.0)
        .center_y()
        .child(field);

    let items = palette::build_items(s);
    let order = palette::filter_items(&items, &s.palette.query.text);
    let active = if order.is_empty() {
        None
    } else {
        Some(s.palette.active.min(order.len() - 1))
    };
    let popup_items: Vec<PopupItem> = order
        .iter()
        .enumerate()
        .map(|(row_index, &index)| {
            let item = &items[index];
            let mut row_item = palette_row(item, &s.palette.query.text, k, &t)
                .leading(rune::icon(item.icon, 14.0).color(t.icon_muted))
                .selected(Some(row_index) == active);
            if let Some(shortcut) = &item.shortcut {
                row_item = row_item.trailing(Keybind::new(shortcut.as_slice()).build(k));
            }
            row_item
        })
        .collect();

    let list = PopupList::<AppState>::new("palette", "")
        .label(t!("shell.palette.list_a11y"))
        .items(popup_items)
        .active(active)
        .width(604.0)
        .max_height(320.0)
        .padding(4.0)
        .empty_message(t!("shell.palette.empty"))
        .on_active(|s: &mut AppState, index: usize| {
            s.palette.active = index;
        })
        .on_choose(|s: &mut AppState, id: &str, tx: &mut Tx| {
            s.run_palette_id(id, tx);
        })
        .build_list(k);

    let footer = row()
        .key("palette-footer")
        .w_full()
        .h(26.0)
        .shrink()
        .px(4.0)
        .gap(10.0)
        .center_y()
        .child(
            row()
                .gap(4.0)
                .center_y()
                .child(
                    text("↑ ↓".to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                )
                .child(
                    text(t!("shell.palette.hint_navigate").to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                ),
        )
        .child(
            row()
                .gap(4.0)
                .center_y()
                .child(
                    text("↵".to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                )
                .child(
                    text(t!("shell.palette.hint_run").to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                ),
        )
        .child(
            row()
                .gap(4.0)
                .center_y()
                .child(
                    text("Esc".to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                )
                .child(
                    text(t!("shell.palette.hint_close").to_string())
                        .font(k.ty.text_xsmall)
                        .color(t.text_faint),
                ),
        )
        .child(el().grow(1.0))
        .child(
            text("Nullpunkt".to_string())
                .font(k.ty.mono)
                .color(t.text_faint),
        );

    let body = col()
        .key("palette-body")
        .w_full()
        .gap(6.0)
        .padding(8.0)
        .child(search)
        .child(list)
        .child(footer);

    Dialog::new("palette", t!("shell.palette.title"))
        .open(true)
        .header(false)
        .close_button(false)
        .body_padded(false)
        .width(620.0)
        .fit()
        .layer_margin(24.0)
        .on_close(|s: &mut AppState| s.close_palette())
        .child(body)
        .build(k, layer);
}
