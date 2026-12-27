//! Collapsible MCP proposal panel shown in a SQL tab while MCP is
//! enabled (port of `src/components/mcp/McpQueryPanel.tsx`). Proposals are only
//! text: the panel never executes them — the user inserts or replaces them into
//! the editor and runs them through the normal guarded path.

use rune::{Cursor, El, ScrollSpec, TextStyle, col, row, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit};
use rune_theme_opencode::icons as ic;

use crate::mcp::{
    ClassificationTone, classification_label, classification_tone, format_proposal_time, now_millis,
};
use crate::sql::danger_kind_label;
use crate::state::AppState;
use crate::tokens::Tokens;

fn classification_badge_variant(tone: ClassificationTone) -> BadgeVariant {
    match tone {
        ClassificationTone::Accent => BadgeVariant::Accent,
        ClassificationTone::Warning => BadgeVariant::Warning,
        ClassificationTone::Neutral => BadgeVariant::Neutral,
    }
}

pub fn view(s: &AppState, tab_id: &str, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let proposals = s.mcp_ui.proposals(tab_id);
    let collapsed = s.mcp_ui.collapsed(tab_id);
    let profile_id = s
        .tabs
        .session_of_tab(tab_id)
        .and_then(|session| s.conn.session(session))
        .map(|session| session.profile_id);
    let exposed = s.mcp_ui.is_exposed(profile_id);
    let now = if s.mcp_ui.now_ms > 0 {
        s.mcp_ui.now_ms
    } else {
        now_millis()
    };
    let tab = tab_id.to_string();

    let mut toggle = row()
        .key("mcp-toggle")
        .shrink()
        .gap(6.0)
        .center_y()
        .focusable(true)
        .role("button")
        .label(if collapsed {
            t!("settings.panel.show")
        } else {
            t!("settings.panel.hide")
        })
        .cursor(Cursor::Pointer)
        .on_press({
            let tab = tab.clone();
            move |s: &mut AppState| s.mcp_toggle_panel(&tab)
        })
        .child(
            rune::icon(
                if collapsed {
                    &ic::CHEVRON_RIGHT
                } else {
                    &ic::CHEVRON_DOWN
                },
                14.0,
            )
            .color(t.text_muted)
            .a11y_hidden(),
        )
        .child(rune::icon(&ic::BRAIN, 14.0).color(t.accent).a11y_hidden())
        .child(
            text("MCP".to_string())
                .font(TextStyle {
                    weight: 560.0,
                    ..k.ty.ui_compact
                })
                .color(t.text),
        );
    if !proposals.is_empty() {
        toggle = toggle.child(
            Badge::new(proposals.len().to_string())
                .variant(BadgeVariant::Accent)
                .build(k)
                .help(t!("settings.panel.badge_help")),
        );
    }

    let status_text = if exposed {
        t!("settings.panel.status_readable")
    } else {
        t!("settings.panel.status_not_shared")
    };
    let mut header = row()
        .key("mcp-header")
        .w_full()
        .h(32.0)
        .shrink()
        .px(10.0)
        .gap(8.0)
        .center_y()
        .child(toggle)
        .child(
            text(status_text.to_string())
                .key("mcp-access-status")
                .font(k.ty.text_small)
                .color(t.text_faint)
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .help(if exposed {
                    t!("settings.panel.status_readable_help")
                } else {
                    t!("settings.panel.status_not_shared_help")
                }),
        );
    if !proposals.is_empty() {
        let clear_tab = tab.clone();
        header = header.child(
            Button::new(t!("settings.panel.clear_all"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .help(t!("settings.panel.clear_all_help"))
                .on_press(move |s: &mut AppState| s.mcp_clear_tab_proposals(&clear_tab))
                .build(k)
                .key("mcp-clear-all"),
        );
    }

    let mut panel = col()
        .key("mcp-panel")
        .w_full()
        .shrink()
        .max_h(300.0)
        .min_h(0.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(header);

    if !collapsed {
        let mut body = col()
            .key("mcp-body")
            .w_full()
            .shrink()
            .min_h(0.0)
            .max_h(236.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .border_sides([1.0, 0.0, 0.0, 0.0], t.border);
        if proposals.is_empty() {
            let message = if exposed {
                t!("settings.panel.empty_exposed")
            } else {
                t!("settings.panel.empty_not_exposed")
            };
            body = body.child(
                text(message.to_string())
                    .key("mcp-empty")
                    .font(k.ty.ui_compact)
                    .color(t.text_muted)
                    .wrap()
                    .px(10.0)
                    .py(8.0),
            );
        } else {
            for proposal in proposals {
                let id = proposal.id;
                let id_text = id.to_string();
                let expanded = s.mcp_ui.expanded_proposals.contains(&id);
                let sql_lines = proposal.sql.lines().count().max(1);
                let long_sql = sql_lines > 8 || proposal.sql.chars().count() > 480;
                let classification = classification_label(&proposal.classification);
                let variant =
                    classification_badge_variant(classification_tone(&proposal.classification));
                let mut badges = row().key("mcp-badges").gap(4.0).center_y().child(
                    Badge::new(classification)
                        .variant(variant)
                        .build(k)
                        .help(tf!(
                            "settings.panel.classification_help",
                            classification = proposal.classification
                        )),
                );
                for danger in &proposal.dangers {
                    badges = badges.child(
                        Badge::new(danger_kind_label(danger.kind))
                            .variant(BadgeVariant::Danger)
                            .build(k)
                            .help(tf!(
                                "settings.panel.statement_help",
                                number = danger.statement_index + 1,
                                snippet = danger.snippet
                            )),
                    );
                }
                let mut item =
                    col()
                        .key(format!("mcp-proposal-{id_text}"))
                        .w_full()
                        .shrink()
                        .gap(5.0)
                        .px(10.0)
                        .py(8.0)
                        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                        .child(
                            row()
                                .w_full()
                                .gap(8.0)
                                .center_y()
                                .child(
                                    text(proposal.title.clone().unwrap_or_else(|| {
                                        t!("settings.panel.untitled").to_string()
                                    }))
                                    .font(TextStyle {
                                        weight: 560.0,
                                        ..k.ty.ui_compact
                                    })
                                    .color(t.text)
                                    .truncate()
                                    .grow(1.0)
                                    .shrink()
                                    .min_w(0.0),
                                )
                                .child(
                                    text(format_proposal_time(proposal.created_at, now))
                                        .font(t.numeric)
                                        .color(t.text_faint)
                                        .shrink(),
                                ),
                        )
                        .child(badges);
                if let Some(explanation) = proposal
                    .explanation
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                {
                    item = item.child(
                        text(explanation.to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text_muted)
                            .wrap(),
                    );
                }
                let preview_h = if expanded { 300.0 } else { 164.0 };
                item = item.child(
                    col()
                        .key(format!("mcp-sql-{id_text}"))
                        .w_full()
                        .max_h(preview_h)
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
                            text(proposal.sql.clone())
                                .key(format!("mcp-sql-text-{id_text}"))
                                .font(TextStyle {
                                    size: k.text_size(13.0),
                                    line_height: k.text_size(19.0),
                                    ..k.ty.mono
                                })
                                .color(t.text)
                                .wrap()
                                .selectable(true),
                        ),
                );
                if long_sql {
                    let expand_id = id;
                    item = item.child(
                        row()
                            .key(format!("mcp-expand-{id_text}"))
                            .shrink()
                            .role("button")
                            .focusable(true)
                            .cursor(Cursor::Pointer)
                            .on_press(move |s: &mut AppState| {
                                s.mcp_toggle_proposal_expanded(expand_id)
                            })
                            .child(
                                text(
                                    if expanded {
                                        t!("settings.panel.show_less")
                                    } else {
                                        t!("settings.panel.show_more")
                                    }
                                    .to_string(),
                                )
                                .font(k.ty.text_xsmall)
                                .color(t.accent),
                            ),
                    );
                }
                let insert_tab = tab.clone();
                let replace_tab = tab.clone();
                let copy_tab = tab.clone();
                let dismiss_tab = tab.clone();
                let copied = s
                    .mcp_ui
                    .copied_proposal
                    .is_some_and(|(copied_id, _)| copied_id == id);
                item = item.child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .center_y()
                        .child(
                            Button::new(t!("settings.panel.insert"))
                                .variant(ButtonVariant::Outline)
                                .control_size(ControlSize::Small)
                                .help(t!("settings.panel.insert_help"))
                                .on_press(move |s: &mut AppState, tx: &mut rune::Tx| {
                                    if s.mcp_apply_proposal(&insert_tab, id, false, tx) {
                                        tx.instant();
                                    }
                                })
                                .build(k)
                                .key(format!("mcp-insert-{id_text}")),
                        )
                        .child(
                            Button::new(t!("settings.panel.replace"))
                                .variant(ButtonVariant::Outline)
                                .control_size(ControlSize::Small)
                                .help(t!("settings.panel.replace_help"))
                                .on_press(move |s: &mut AppState, tx: &mut rune::Tx| {
                                    if s.mcp_apply_proposal(&replace_tab, id, true, tx) {
                                        tx.instant();
                                    }
                                })
                                .build(k)
                                .key(format!("mcp-replace-{id_text}")),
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
                            .on_press(move |s: &mut AppState, tx: &mut rune::Tx| {
                                if s.mcp_copy_proposal(&copy_tab, id, tx) {
                                    tx.instant();
                                }
                            })
                            .build(k)
                            .key(format!("mcp-copy-{id_text}")),
                        )
                        .child(rune::el().grow(1.0))
                        .child(
                            Button::new(t!("common.action.dismiss"))
                                .variant(ButtonVariant::GhostMuted)
                                .control_size(ControlSize::Small)
                                .help(t!("settings.panel.dismiss_help"))
                                .on_press(move |s: &mut AppState| {
                                    s.mcp_dismiss_proposal(&dismiss_tab, id)
                                })
                                .build(k)
                                .key(format!("mcp-dismiss-{id_text}")),
                        ),
                );
                body = body.child(item);
            }
        }
        body = body.child(
            text(t!("settings.panel.footer").to_string())
                .key("mcp-footer-note")
                .w_full()
                .shrink()
                .px(10.0)
                .py(6.0)
                .font(k.ty.text_xsmall)
                .color(t.text_faint)
                .wrap()
                .border_sides([1.0, 0.0, 0.0, 0.0], t.border),
        );
        panel = panel.child(body);
    }
    panel
}
