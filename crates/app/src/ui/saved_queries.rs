//! Saved query dialogs: the name dialog (rename a SQL tab, save a query under
//! a name), the list of saved queries and its delete confirmation.

use rune::{El, ScrollSpec, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Kit, TextInput,
};
use rune_theme_opencode::icons as ic;

use crate::manager::db_kind_label;
use crate::palette::mod_label;
use crate::saved_queries::{NameTarget, SavedQuery};
use crate::state::AppState;
use crate::tokens::Tokens;
use crate::ui::{KIND_LOGO_SIZE, kind_logo};

pub fn build_name(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let (title, action) = match &s.query_ui.name_target {
        Some(NameTarget::RenameTab(_)) => {
            (t!("sql.saved.rename_tab_title"), t!("common.action.rename"))
        }
        Some(NameTarget::SaveTab(_)) => (t!("sql.saved.save_title"), t!("common.action.save")),
        Some(NameTarget::RenameSaved(_)) => {
            (t!("sql.saved.rename_title"), t!("common.action.rename"))
        }
        None => return,
    };
    let error = s.query_ui.name_error.as_deref();

    let field = TextInput::new(&s.query_ui.name_edit)
        .width(None)
        .label(t!("sql.saved.name_label_a11y"))
        .invalid(error.is_some())
        .autofocus()
        .select_all_on_focus(true)
        .on_edit(|s: &mut AppState| &mut s.query_ui.name_edit)
        .on_change(|s: &mut AppState, _tx: &mut Tx| {
            s.query_ui.name_error = None;
        })
        .on_submit(|s: &mut AppState, _tx: &mut Tx| s.submit_query_name())
        .build(k)
        .key("query-name-input");

    let mut body = col().key("query-name-body").w_full().gap(8.0).child(field);
    if let Some(error) = error {
        body = body.child(
            text(error.to_string())
                .key("query-name-error")
                .role("alert")
                .font(k.ty.body)
                .color(t.danger)
                .wrap(),
        );
    }

    let footer = row()
        .key("query-name-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.close_query_name())
                .build(k)
                .key("query-name-cancel"),
        )
        .child(
            Button::new(action)
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.submit_query_name())
                .build(k)
                .key("query-name-submit"),
        );

    Dialog::new("query-name", title)
        .open(true)
        .width(420.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .close_button(false)
        .on_close(|s: &mut AppState| s.close_query_name())
        .child(body)
        .footer(footer)
        .build(k, layer);
}

pub fn build_list(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let connected = s.active_session().map(|session| session.kind);
    let mut body = col().key("saved-queries-body").w_full().min_w(0.0).gap(8.0);

    for (key, error) in [
        ("saved-queries-load-error", s.saved_queries.load_error()),
        ("saved-queries-error", s.query_ui.list_error.as_deref()),
    ] {
        if let Some(error) = error {
            body = body.child(
                text(error.to_string())
                    .key(key)
                    .role("alert")
                    .font(k.ty.body)
                    .color(t.danger)
                    .wrap(),
            );
        }
    }

    // The active engine first, then by name.
    let mut queries: Vec<&SavedQuery> = s.saved_queries.list().iter().collect();
    queries.sort_by_cached_key(|query| (Some(query.kind) != connected, query.name.to_lowercase()));

    if queries.is_empty() {
        body = body.child(
            text(tf!("sql.saved.empty", modifier = mod_label()))
                .key("saved-queries-empty")
                .font(k.ty.body)
                .color(t.text_muted)
                .wrap(),
        );
    } else {
        if connected.is_none() {
            body = body.child(
                text(t!("sql.saved.offline").to_string())
                    .key("saved-queries-offline")
                    .font(k.ty.body)
                    .color(t.text_muted)
                    .wrap(),
            );
        }
        let mut list = col().key("saved-queries-rows").w_full().min_w(0.0).gap(4.0);
        for query in queries {
            list = list.child(query_row(query, connected.is_some(), k));
        }
        body = body.child(
            col()
                .key("saved-queries-scroll")
                .w_full()
                .max_h(360.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(list),
        );
    }

    Dialog::new("saved-queries", t!("sql.saved.list_title"))
        .open(true)
        .width(560.0)
        .fit()
        .body_padded(true)
        .on_close(|s: &mut AppState| s.close_saved_queries())
        .child(body)
        .build(k, layer);
}

fn query_row(query: &SavedQuery, connected: bool, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let id = query.id;
    let mut open = Button::new(t!("common.action.open"))
        .variant(ButtonVariant::Outline)
        .control_size(ControlSize::Small)
        .disabled(!connected)
        .on_press(move |s: &mut AppState| {
            s.open_saved_query(id);
        });
    if !connected {
        open = open.help(t!("sql.saved.open_offline_help"));
    }
    row()
        .key(format!("saved-row-{id}"))
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .py(4.0)
        .child(kind_logo(query.kind, KIND_LOGO_SIZE, t.icon_muted).shrink())
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(query.name.clone())
                        .key(format!("saved-name-{id}"))
                        .font(k.ty.body)
                        .color(t.text)
                        .truncate()
                        .w_full()
                        .min_w(0.0)
                        .help(query.name.clone()),
                )
                .child(
                    text(db_kind_label(query.kind).to_string())
                        .key(format!("saved-kind-{id}"))
                        .font(k.ty.text_small)
                        .color(t.text_faint),
                ),
        )
        .child(open.build(k).key(format!("saved-open-{id}")))
        .child(
            IconButton::new(&ic::EDIT)
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostMuted)
                .label(tf!("sql.saved.rename_a11y", name = query.name))
                .help(t!("common.action.rename"))
                .on_press(move |s: &mut AppState| s.open_rename_saved(id))
                .build(k)
                .key(format!("saved-rename-{id}")),
        )
        .child(
            IconButton::new(&ic::TRASH)
                .control_size(ControlSize::Small)
                .variant(IconButtonVariant::GhostDanger)
                .label(tf!("sql.saved.delete_a11y", name = query.name))
                .help(t!("common.action.delete"))
                .on_press(move |s: &mut AppState| s.request_delete_saved(id))
                .build(k)
                .key(format!("saved-delete-{id}")),
        )
}

pub fn build_confirm_delete(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let Some(query) = s.query_ui.delete.and_then(|id| s.saved_queries.get(id)) else {
        return;
    };
    let body = col()
        .key("confirm-delete-query-body")
        .w_full()
        .gap(8.0)
        .child(
            text(tf!("sql.saved.delete_question", name = query.name))
                .font(k.ty.body)
                .color(t.text_muted)
                .wrap(),
        );
    let footer = row()
        .key("confirm-delete-query-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.cancel_delete_saved())
                .build(k)
                .key("confirm-delete-query-cancel"),
        )
        .child(
            Button::new(t!("sql.saved.delete_confirm"))
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.confirm_delete_saved())
                .build(k)
                .key("confirm-delete-query-confirm"),
        );
    Dialog::new("confirm-delete-query", t!("sql.saved.delete_title"))
        .open(true)
        .width(420.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .close_button(false)
        .on_close(|s: &mut AppState| s.cancel_delete_saved())
        .child(body)
        .footer(footer)
        .build(k, layer);
}
