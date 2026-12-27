//! Rune view of the Backup & restore dialog (port of `BackupDialog.tsx`):
//! Backup/Restore tabs, tool detection hint, all backup and restore options,
//! progress + virtualized log view, result views and the restore danger
//! confirmation dialog.

use rune::{
    Color, Cursor, El, GrowthSpec, KeyEvent, ScrollSpec, TextStyle, Tx, col, el, row, text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Checkbox, ControlSize, Dialog, Kit, RadioGroup,
    RadioItem, Select, SelectAppearance, SelectOption, Spinner,
};
use rune_theme_opencode::icons as ic;

use crate::backup::{
    BACKUP_COMPRESSION_OPTIONS, BACKUP_LOG_LIMIT, BackupDialogTab, BackupToolName, JobKind,
    JobPhase, JobResult, PLAIN_GZIP_LEVEL_OPTIONS, backup_format_label, compression_label,
    file_name_from_path, join_tool_labels, missing_backup_tools, required_backup_tools,
    restore_options_for_format, restore_source_label, restore_tool_for_format, tool_version_label,
};
use crate::state::AppState;
use crate::tokens::{Tokens, format_bytes, format_ms};

fn mono(k: &Kit, size: f32) -> TextStyle {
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

fn note(k: &Kit, value: &str) -> El {
    let t = Tokens::new(k);
    text(value.to_string())
        .font(k.ty.ui_compact)
        .color(t.text_muted)
        .wrap()
}

fn card(k: &Kit, key: &str) -> El {
    let t = Tokens::new(k);
    col()
        .key(key)
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .fill(k.c.layer_01)
        .px(14.0)
        .py(11.0)
}

pub fn build(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let running = s.backup.phase.running();
    let body = col()
        .key("backup-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(tab_bar(s, k))
        .child(tool_hint(s, k))
        .child(main_content(s, k, layer));

    Dialog::new("backup", t!("backup.dialog.title"))
        .description(t!("backup.dialog.description"))
        .open(true)
        .width(780.0)
        .height(660.0)
        .layer_margin(32.0)
        .body_padded(false)
        .close_disabled(running)
        .close_button(!running)
        .on_close(|s: &mut AppState| s.backup_close_requested())
        .child(body)
        .footer(footer(s, k))
        .build(k, layer);
}

fn tab_bar(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let locked = !s.backup.phase.idle();
    let tab = s.backup.tab;
    let make_tab = |target: BackupDialogTab, key: &str| -> El {
        let selected = tab == target;
        col()
            .key(key)
            .role("tab")
            .label(target.label())
            .shrink()
            .pt(2.0)
            .pb(3.0)
            .px(10.0)
            .border_sides(
                [0.0, 0.0, 2.0, 0.0],
                if selected {
                    t.accent
                } else {
                    Color::TRANSPARENT
                },
            )
            .focusable(!locked)
            .cursor(if locked {
                Cursor::Default
            } else {
                Cursor::Pointer
            })
            .on_press(move |s: &mut AppState| s.backup_set_tab(target))
            .child(
                text(target.label().to_string())
                    .font(k.ty.ui_medium)
                    .color(if selected {
                        t.text
                    } else if locked {
                        t.text_faint
                    } else {
                        t.text_muted
                    }),
            )
    };
    row()
        .key("backup-tabs")
        .role("tablist")
        .w_full()
        .shrink()
        .px(10.0)
        .gap(2.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .on_key(|s: &mut AppState, ev: &KeyEvent, _tx: &mut Tx| {
            if !s.backup.phase.idle() {
                return false;
            }
            match ev.key {
                rune::Key::Left | rune::Key::Right => {
                    let next = match s.backup.tab {
                        BackupDialogTab::Backup => BackupDialogTab::Restore,
                        BackupDialogTab::Restore => BackupDialogTab::Backup,
                    };
                    s.backup_set_tab(next);
                    true
                }
                _ => false,
            }
        })
        .child(make_tab(BackupDialogTab::Backup, "backup-tab-backup"))
        .child(make_tab(BackupDialogTab::Restore, "backup-tab-restore"))
}

fn tool_hint(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    if s.conn.active_session.is_none() {
        return el().a11y_hidden();
    }
    let tab = s.backup.tab;
    let restore_format = s.backup.restore_format();
    let mut content = col().key("backup-tools-hint-content").w_full().gap(8.0);
    if s.backup.tools_loading {
        content = content.child(
            row()
                .key("backup-tools-loading")
                .role("status")
                .gap(6.0)
                .center_y()
                .child(
                    Spinner::new()
                        .size(k.text_size(11.0))
                        .color(t.icon_muted)
                        .build(k),
                )
                .child(
                    text(t!("backup.tools.checking").to_string())
                        .font(k.ty.text_small)
                        .color(t.text_muted),
                ),
        );
    } else if let Some(error) = &s.backup.tools_error {
        content = content
            .child(crate::ui::error_box::error_details(
                k,
                error,
                "backup-tools-error",
            ))
            .child(
                Button::new(t!("common.action.retry"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut AppState| s.backup_load_tools())
                    .build(k)
                    .key("backup-tools-retry"),
            );
    } else if let Some(status) = &s.backup.tools_status {
        let relevant: Vec<BackupToolName> = match tab {
            BackupDialogTab::Backup => vec![BackupToolName::PgDump],
            BackupDialogTab::Restore => match restore_format {
                None => vec![BackupToolName::PgRestore, BackupToolName::Psql],
                Some(format) if crate::backup::is_pg_restore_format(format) => {
                    vec![BackupToolName::PgRestore]
                }
                Some(_) => vec![BackupToolName::Psql],
            },
        };
        let mut tool_row = row()
            .key("backup-tools-summary")
            .w_full()
            .gap(12.0)
            .flex_wrap()
            .center_y()
            .child(
                text(t!("backup.tools.summary").to_string())
                    .font(k.ty.text_small)
                    .color(t.text_muted),
            );
        for tool in relevant {
            let info = tool.info(status);
            let label = match info {
                Some(info) => format!("{} {}", tool.label(), tool_version_label(Some(info))),
                None => tf!("backup.tools.status_missing", tool = tool.label()),
            };
            tool_row = tool_row.child(
                text(label)
                    .key(format!("backup-tool-status-{}", tool.key()))
                    .font(mono(k, 12.0))
                    .color(if info.is_some() {
                        t.text_faint
                    } else {
                        t.warning
                    }),
            );
        }
        content = content.child(tool_row);

        let required = required_backup_tools(
            tab,
            if tab == BackupDialogTab::Restore {
                restore_format
            } else {
                None
            },
        );
        let missing = missing_backup_tools(status, &required);
        let both_restore_missing = tab == BackupDialogTab::Restore
            && restore_format.is_none()
            && status.pg_restore.is_none()
            && status.psql.is_none();
        if !missing.is_empty() || both_restore_missing {
            let notice_tools: Vec<BackupToolName> = if !missing.is_empty() {
                missing.clone()
            } else {
                vec![BackupToolName::PgRestore, BackupToolName::Psql]
            };
            let message = tn!(
                "backup.tools.missing",
                notice_tools.len(),
                tools = join_tool_labels(&notice_tools)
            );
            let notice = col()
                .key("backup-tools-missing")
                .role("status")
                .w_full()
                .gap(8.0)
                .radius(t.radius_sm)
                .fill(k.c.warning.bg)
                .border(1.0, k.alpha(k.c.warning.fg, 0.5))
                .px(10.0)
                .py(8.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_start()
                        .child(
                            rune::icon(&ic::WARNING, 14.0)
                                .color(t.warning)
                                .shrink()
                                .a11y_hidden(),
                        )
                        .child(
                            text(message)
                                .font(k.ty.ui_compact)
                                .color(t.text)
                                .wrap()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0),
                        ),
                )
                .child(
                    row()
                        .gap(8.0)
                        .flex_wrap()
                        .child(
                            Button::new(t!("backup.tools.choose_folder"))
                                .variant(ButtonVariant::Neutral)
                                .control_size(ControlSize::Small)
                                .icon(&ic::FOLDER)
                                .disabled(s.backup.tools_busy)
                                .on_press(|s: &mut AppState, tx: &mut Tx| {
                                    s.backup_pick_tools_dir(tx)
                                })
                                .build(k)
                                .key("backup-tools-choose"),
                        )
                        .child(
                            Button::new(t!("backup.tools.open_settings"))
                                .variant(ButtonVariant::GhostMuted)
                                .control_size(ControlSize::Small)
                                .on_press(|s: &mut AppState| {
                                    s.open_settings(Some(
                                        crate::settings::SettingsSection::BackupTools,
                                    ))
                                })
                                .build(k)
                                .key("backup-tools-open-settings"),
                        ),
                );
            content = content.child(notice);
        }
    }
    col()
        .key("backup-tools-hint")
        .w_full()
        .shrink()
        .px(16.0)
        .py(9.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(content)
}

fn main_content(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    if s.conn.active_session.is_none() {
        return col()
            .key("backup-no-session")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .px(16.0)
            .py(24.0)
            .child(
                text(t!("backup.session.none_help").to_string())
                    .font(k.ty.body)
                    .color(t.text_muted)
                    .wrap(),
            );
    }
    if s.backup.phase.running() {
        return running_view(s, k);
    }
    if !s.backup.phase.idle() {
        return result_view(s, k);
    }
    let scroll = col()
        .key("backup-form-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let pane = match s.backup.tab {
        BackupDialogTab::Backup => backup_form(s, k, layer),
        BackupDialogTab::Restore => restore_form(s, k),
    };
    scroll.child(pane)
}

fn backup_form(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let b = &s.backup;
    let mut root = col()
        .key("backup-panel-backup")
        .w_full()
        .gap(12.0)
        .px(16.0)
        .py(12.0);

    // Format
    let format_group = RadioGroup::new()
        .key("backup-format")
        .label(t!("backup.format.title"))
        .hide_label()
        .gap(9.0)
        .item(
            RadioItem::new(
                backup_format_label(app_core::dto::BackupFormat::Custom),
                b.format == app_core::dto::BackupFormat::Custom,
            )
            .key("backup-format-custom")
            .description(t!("backup.format.custom_help"))
            .on_select(|s: &mut AppState| s.backup_set_format(app_core::dto::BackupFormat::Custom)),
        )
        .item(
            RadioItem::new(
                backup_format_label(app_core::dto::BackupFormat::Plain),
                b.format == app_core::dto::BackupFormat::Plain,
            )
            .key("backup-format-plain")
            .description(t!("backup.format.plain_help"))
            .on_select(|s: &mut AppState| s.backup_set_format(app_core::dto::BackupFormat::Plain)),
        )
        .build(k);
    root = root.child(
        card(k, "backup-section-format")
            .child(micro(k, t!("backup.format.section")))
            .child(format_group),
    );

    // Compression
    let mut compression =
        card(k, "backup-section-compression").child(micro(k, t!("backup.compression.section")));
    if b.format == app_core::dto::BackupFormat::Plain {
        let gzip_check = Checkbox::new(b.plain_gzip)
            .label(t!("backup.compression.gzip_label"))
            .hide_label()
            .on_toggle(|s: &mut AppState| {
                let next = !s.backup.plain_gzip;
                s.backup_set_plain_gzip(next);
            })
            .build(k)
            .key("backup-plain-gzip");
        compression = compression.child(
            row()
                .key("backup-plain-gzip-row")
                .w_full()
                .gap(8.0)
                .items_start()
                .child(col().shrink().pt(1.0).child(gzip_check))
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(t!("backup.compression.gzip_label").to_string())
                                .font(k.ty.ui_compact)
                                .color(t.text),
                        )
                        .child(
                            text(t!("backup.compression.gzip_help").to_string())
                                .font(k.ty.text_small)
                                .color(t.text_muted),
                        ),
                ),
        );
        let options: Vec<SelectOption> = PLAIN_GZIP_LEVEL_OPTIONS
            .iter()
            .map(|(value, _)| SelectOption::new(value.to_string(), compression_label(Some(*value))))
            .collect();
        let current = b.plain_gzip_level.to_string();
        let level_select = Select::options("backup-compression-level", &options)
            .label(t!("backup.compression.level_a11y"))
            .appearance(SelectAppearance::Field)
            .match_trigger_width()
            .control_size(ControlSize::Small)
            .current(Some(current.as_str()))
            .disabled(!b.plain_gzip)
            .open_state(&b.compression_select, |s: &mut AppState| {
                &mut s.backup.compression_select
            })
            .on_choose(|s: &mut AppState, id: &str, _tx: &mut Tx| {
                if let Ok(level) = id.parse::<u8>() {
                    s.backup_set_plain_gzip_level(level);
                }
            })
            .build(k, layer);
        compression = compression.child(
            row()
                .key("backup-compression-level-row")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(t!("backup.compression.level_label").to_string())
                        .font(k.ty.text_small)
                        .color(t.text_muted),
                )
                .child(
                    row()
                        .key("backup-compression-level")
                        .shrink()
                        .child(level_select),
                ),
        );
    } else {
        let options: Vec<SelectOption> = BACKUP_COMPRESSION_OPTIONS
            .iter()
            .map(|(value, _)| {
                let id = value
                    .map(|level| level.to_string())
                    .unwrap_or_else(|| "default".to_string());
                SelectOption::new(id, compression_label(*value))
            })
            .collect();
        let current = b
            .custom_compression
            .map(|level| level.to_string())
            .unwrap_or_else(|| "default".to_string());
        let level_select = Select::options("backup-compression-level", &options)
            .label(t!("backup.compression.level_a11y"))
            .appearance(SelectAppearance::Field)
            .match_trigger_width()
            .control_size(ControlSize::Small)
            .current(Some(current.as_str()))
            .open_state(&b.compression_select, |s: &mut AppState| {
                &mut s.backup.compression_select
            })
            .on_choose(|s: &mut AppState, id: &str, _tx: &mut Tx| {
                let level = if id == "default" {
                    None
                } else {
                    id.parse::<u8>().ok()
                };
                s.backup_set_custom_compression(level);
            })
            .build(k, layer);
        compression = compression.child(
            row()
                .key("backup-compression-level-row")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(t!("backup.compression.level_label").to_string())
                        .font(k.ty.text_small)
                        .color(t.text_muted),
                )
                .child(
                    row()
                        .key("backup-compression-level")
                        .shrink()
                        .child(level_select),
                ),
        );
    }
    root = root.child(compression);

    // Content
    let content_group = RadioGroup::new()
        .key("backup-content")
        .label(t!("backup.content.title"))
        .hide_label()
        .gap(8.0)
        .item(
            RadioItem::new(
                crate::backup::backup_content_label(app_core::dto::BackupContent::All),
                b.content == app_core::dto::BackupContent::All,
            )
            .key("backup-content-all")
            .on_select(|s: &mut AppState| s.backup_set_content(app_core::dto::BackupContent::All)),
        )
        .item(
            RadioItem::new(
                crate::backup::backup_content_label(app_core::dto::BackupContent::SchemaOnly),
                b.content == app_core::dto::BackupContent::SchemaOnly,
            )
            .key("backup-content-schemaOnly")
            .on_select(|s: &mut AppState| {
                s.backup_set_content(app_core::dto::BackupContent::SchemaOnly)
            }),
        )
        .item(
            RadioItem::new(
                crate::backup::backup_content_label(app_core::dto::BackupContent::DataOnly),
                b.content == app_core::dto::BackupContent::DataOnly,
            )
            .key("backup-content-dataOnly")
            .on_select(|s: &mut AppState| {
                s.backup_set_content(app_core::dto::BackupContent::DataOnly)
            }),
        )
        .build(k);
    root = root.child(
        card(k, "backup-section-content")
            .child(micro(k, t!("backup.content.section")))
            .child(content_group),
    );

    // Schemas
    let mut schemas_section =
        card(k, "backup-section-schemas").child(micro(k, t!("backup.schemas.section")));
    if s.explorer.schemas.is_empty() {
        schemas_section = schemas_section.child(note(
            k,
            if s.explorer.schemas_loading {
                t!("backup.schemas.loading")
            } else {
                t!("backup.schemas.empty")
            },
        ));
    } else {
        let mut list = col()
            .key("backup-schemas-list")
            .w_full()
            .gap(4.0)
            .max_h(150.0)
            .min_h(0.0)
            .shrink()
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .fill(k.c.bg_base)
            .px(10.0)
            .py(7.0);
        for (index, schema) in s.explorer.schemas.iter().enumerate() {
            let name = schema.name.clone();
            let checked = b.selected_schemas.contains(&schema.name);
            let toggle_name = name.clone();
            let mut item = row()
                .key(format!("backup-schema-row-{index}"))
                .w_full()
                .gap(7.0)
                .center_y()
                .child(
                    Checkbox::new(checked)
                        .label(name.clone())
                        .hide_label()
                        .on_toggle(move |s: &mut AppState| {
                            s.backup_toggle_schema(&toggle_name);
                        })
                        .build(k)
                        .key(format!("backup-schema-{index}")),
                )
                .child(
                    text(name)
                        .font(mono(k, 12.0))
                        .color(t.text)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                );
            if schema.is_system {
                item = item.child(
                    Badge::new(t!("backup.schemas.system_badge"))
                        .variant(BadgeVariant::Subtle)
                        .build(k),
                );
            }
            list = list.child(item);
        }
        schemas_section = schemas_section.child(list);
    }
    let selected = b.selected_schemas.len();
    let summary = if selected == 0 {
        t!("backup.schemas.all").to_string()
    } else {
        tn!("backup.schemas.selected", selected)
    };
    schemas_section = schemas_section.child(note(k, &summary));
    root = root.child(schemas_section);

    // Owner / privileges options
    root = root.child(
        col()
            .key("backup-section-options")
            .w_full()
            .gap(8.0)
            .child(check_option(
                k,
                "backup-no-owner",
                t!("backup.options.no_owner_label"),
                t!("backup.options.no_owner_help"),
                b.no_owner,
                false,
                |s: &mut AppState| {
                    let next = !s.backup.no_owner;
                    s.backup_set_no_owner(next);
                },
            ))
            .child(check_option(
                k,
                "backup-no-privileges",
                t!("backup.options.no_privileges_label"),
                t!("backup.options.no_privileges_help"),
                b.no_privileges,
                false,
                |s: &mut AppState| {
                    let next = !s.backup.no_privileges;
                    s.backup_set_no_privileges(next);
                },
            )),
    );

    if let Some(error) = &b.action_error {
        root = root.child(crate::ui::error_box::error_details(
            k,
            error,
            "backup-action-error",
        ));
    }
    root
}

fn check_option(
    k: &'static Kit,
    key: &'static str,
    label: &str,
    hint: &str,
    checked: bool,
    disabled: bool,
    on_toggle: impl Fn(&mut AppState) + 'static,
) -> El {
    let t = Tokens::new(k);
    let checkbox = Checkbox::new(checked)
        .label(label.to_string())
        .hide_label()
        .disabled(disabled)
        .on_toggle(on_toggle)
        .build(k)
        .key(key);
    row()
        .key(format!("{key}-row"))
        .w_full()
        .gap(8.0)
        .items_start()
        .opacity(if disabled { 0.5 } else { 1.0 })
        .child(col().shrink().pt(1.0).child(checkbox))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text(label.to_string()).font(k.ty.ui_compact).color(t.text))
                .child(
                    text(hint.to_string())
                        .font(k.ty.text_small)
                        .color(t.text_muted)
                        .wrap(),
                ),
        )
}

fn restore_form(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let b = &s.backup;
    let mut root = col()
        .key("backup-panel-restore")
        .w_full()
        .gap(12.0)
        .px(16.0)
        .py(12.0);

    if s.backup_read_only_blocked() {
        root = root.child(
            col()
                .key("backup-restore-readonly")
                .role("note")
                .w_full()
                .gap(5.0)
                .radius(t.radius_sm)
                .border(1.0, t.border_strong)
                .fill(k.c.layer_02)
                .px(12.0)
                .py(10.0)
                .child(
                    row()
                        .gap(7.0)
                        .items_start()
                        .child(
                            rune::icon(&ic::WARNING, 15.0)
                                .color(t.text_muted)
                                .shrink()
                                .a11y_hidden(),
                        )
                        .child(
                            text(t!("backup.restore.blocked_read_only").to_string())
                                .font(k.ty.ui_medium)
                                .color(t.text),
                        ),
                )
                .child(
                    text(t!("backup.restore.blocked_read_only_help").to_string())
                        .font(k.ty.ui_compact)
                        .color(t.text_muted)
                        .wrap(),
                ),
        );
        if let Some(error) = &b.action_error {
            root = root.child(crate::ui::error_box::error_details(
                k,
                error,
                "backup-action-error",
            ));
        }
        return root;
    }

    let busy = b.busy;
    let mut source = card(k, "backup-section-source")
        .child(micro(k, t!("backup.source.section")))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .flex_wrap()
                .center_y()
                .child(
                    Button::new(t!("backup.source.choose_file"))
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Regular)
                        .icon(&ic::FOLDER)
                        .disabled(busy)
                        .on_press(|s: &mut AppState, tx: &mut Tx| s.backup_pick_restore_file(tx))
                        .build(k)
                        .key("backup-pick-restore-file"),
                )
                .child(
                    Button::new(t!("backup.source.choose_folder"))
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Regular)
                        .icon(&ic::FOLDER)
                        .disabled(busy)
                        .on_press(|s: &mut AppState, tx: &mut Tx| s.backup_pick_restore_dir(tx))
                        .build(k)
                        .key("backup-pick-restore-dir"),
                )
                .child(match &b.restore_picked {
                    Some(picked) => text(picked.file_name.clone())
                        .key("backup-restore-file-name")
                        .font(mono(k, 13.0))
                        .color(t.text)
                        .wrap(),
                    None => text(t!("backup.source.none").to_string())
                        .key("backup-restore-no-file")
                        .font(k.ty.ui_compact)
                        .color(t.text_muted),
                }),
        )
        .child(note(k, t!("backup.source.formats_help")));
    if let Some(picked) = &b.restore_picked {
        source = source
            .child(detail_row(
                k,
                t!("backup.source.detected_format"),
                restore_source_label(picked),
                "backup-restore-format",
            ))
            .child(detail_row(
                k,
                if picked.format == app_core::dto::BackupFormat::Directory {
                    t!("backup.source.total_size")
                } else {
                    t!("backup.source.size")
                },
                format_bytes(picked.size_bytes.map(|bytes| bytes as f64)),
                "backup-restore-size",
            ));
    }
    root = root.child(source);

    let plain = b.restore_format() == Some(app_core::dto::BackupFormat::Plain);
    let mut options = card(k, "backup-section-restore-options")
        .child(micro(k, t!("backup.options.restore_section")));
    if plain {
        options = options.child(note(k, t!("backup.options.plain_note")));
    }
    options = options
        .child(check_option(
            k,
            "backup-restore-clean",
            t!("backup.options.clean_label"),
            t!("backup.options.clean_help"),
            if plain { false } else { b.clean },
            plain,
            |s: &mut AppState| {
                let next = !s.backup.clean;
                s.backup_set_clean(next);
            },
        ))
        .child(check_option(
            k,
            "backup-restore-no-owner",
            t!("backup.options.no_owner_label"),
            t!("backup.options.restore_no_owner_help"),
            if plain { false } else { b.restore_no_owner },
            plain,
            |s: &mut AppState| {
                let next = !s.backup.restore_no_owner;
                s.backup_set_restore_no_owner(next);
            },
        ))
        .child(check_option(
            k,
            "backup-restore-single-transaction",
            t!("backup.options.single_transaction_label"),
            t!("backup.options.single_transaction_help"),
            b.single_transaction,
            false,
            |s: &mut AppState| {
                let next = !s.backup.single_transaction;
                s.backup_set_single_transaction(next);
            },
        ))
        .child(check_option(
            k,
            "backup-restore-stop-on-error",
            t!("backup.options.stop_on_error_label"),
            t!("backup.options.stop_on_error_help"),
            b.stop_on_error,
            false,
            |s: &mut AppState| {
                let next = !s.backup.stop_on_error;
                s.backup_set_stop_on_error(next);
            },
        ));
    root = root.child(options);

    if let Some(error) = &b.action_error {
        root = root.child(crate::ui::error_box::error_details(
            k,
            error,
            "backup-action-error",
        ));
    }
    root
}

fn detail_row(k: &Kit, label: &str, value: String, key: &str) -> El {
    let t = Tokens::new(k);
    row()
        .w_full()
        .gap(12.0)
        .items_start()
        .child(
            text(label.to_string())
                .font(k.ty.text_small)
                .color(t.text_muted)
                .w(110.0)
                .shrink(),
        )
        .child(
            text(value)
                .key(key)
                .font(mono(k, 13.0))
                .color(t.text)
                .wrap()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

fn running_view(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let (kind, picked) = match &s.backup.phase {
        JobPhase::Running { kind, picked } => (*kind, picked.clone()),
        _ => return el(),
    };
    let database = s.backup_database_name();
    let starting = s.backup.job_id.is_none();
    let (title, subtitle) = if kind.is_backup() {
        (
            tf!("backup.running.backup_title", database = database),
            if starting {
                tf!("backup.running.writing_starting", file = picked.file_name)
            } else {
                tf!("backup.running.writing", file = picked.file_name)
            },
        )
    } else {
        (
            tf!("backup.running.restore_title", file = picked.file_name),
            if starting {
                tf!("backup.running.restoring_starting", database = database)
            } else {
                tf!("backup.running.restoring", database = database)
            },
        )
    };
    let mut root = col()
        .key("backup-running")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .px(16.0)
        .py(12.0)
        .child(
            row()
                .key("backup-running-status")
                .role("status")
                .w_full()
                .gap(8.0)
                .items_start()
                .child(
                    col().shrink().pt(2.0).child(
                        Spinner::new()
                            .size(k.text_size(14.0))
                            .color(t.accent)
                            .build(k),
                    ),
                )
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(title)
                                .key("backup-running-title")
                                .font(k.ty.ui_medium)
                                .color(t.text),
                        )
                        .child(
                            text(subtitle)
                                .key("backup-running-subtitle")
                                .font(k.ty.ui_compact)
                                .color(t.text_muted)
                                .wrap(),
                        ),
                ),
        );
    if let Some(error) = &s.backup.cancel_error {
        root = root.child(crate::ui::error_box::error_details(
            k,
            error,
            "backup-cancel-error",
        ));
    }
    root = root.child(log_panel(s, k));
    root
}

fn result_view(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mut root = col()
        .key("backup-result")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .px(16.0)
        .py(12.0);
    match &s.backup.phase {
        JobPhase::Success {
            kind,
            picked,
            result,
        } => {
            let file_name = {
                let from_path = file_name_from_path(result.path());
                if from_path.is_empty() {
                    picked.file_name.clone()
                } else {
                    from_path
                }
            };
            let bytes = match (kind, result) {
                (JobKind::Backup, JobResult::Backup(backup)) => Some(backup.bytes as f64),
                _ => picked.size_bytes.map(|value| value as f64),
            };
            let warnings = result.warnings();
            let mut success = col()
                .key("backup-success")
                .role("status")
                .w_full()
                .gap(10.0)
                .radius(t.radius_sm)
                .fill(k.c.success.bg)
                .border(1.0, k.alpha(k.c.success.fg, 0.5))
                .px(12.0)
                .py(9.0)
                .child(
                    row()
                        .gap(8.0)
                        .items_start()
                        .child(
                            rune::icon(&ic::CIRCLE_CHECK, 15.0)
                                .color(t.success)
                                .shrink()
                                .a11y_hidden(),
                        )
                        .child(
                            col()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0)
                                .gap(1.0)
                                .child(
                                    text(
                                        if kind.is_backup() {
                                            t!("backup.result.backup_complete")
                                        } else {
                                            t!("backup.result.restore_complete")
                                        }
                                        .to_string(),
                                    )
                                    .key("backup-success-title")
                                    .font(k.ty.ui_medium)
                                    .color(t.text),
                                )
                                .child(
                                    text(file_name.clone())
                                        .font(mono(k, 12.0))
                                        .color(t.text_muted)
                                        .wrap(),
                                ),
                        ),
                );
            success = success.child(detail_row(
                k,
                if kind.is_backup() {
                    t!("backup.result.file_name")
                } else {
                    t!("backup.result.backup")
                },
                file_name,
                "backup-result-file",
            ));
            success = success
                .child(detail_row(
                    k,
                    t!("backup.source.size"),
                    format_bytes(bytes),
                    "backup-result-size",
                ))
                .child(detail_row(
                    k,
                    t!("backup.result.duration"),
                    format_ms(Some(result.duration_ms() as f64)),
                    "backup-result-duration",
                ));
            if warnings.is_empty() {
                success = success.child(detail_row(
                    k,
                    t!("backup.result.warnings"),
                    t!("backup.result.no_warnings").to_string(),
                    "backup-result-warnings",
                ));
            } else {
                let mut warning_col = col().gap(3.0).child(
                    text(tn!("backup.result.warning_count", warnings.len()))
                        .key("backup-result-warnings")
                        .font(mono(k, 12.0))
                        .color(t.warning),
                );
                for (index, warning) in warnings.iter().enumerate() {
                    warning_col = warning_col.child(
                        text(warning.clone())
                            .key(format!("backup-result-warning-{index}"))
                            .font(mono(k, 12.0))
                            .color(t.text_muted)
                            .wrap(),
                    );
                }
                success = success.child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .items_start()
                        .child(
                            text(t!("backup.result.warnings").to_string())
                                .font(k.ty.text_small)
                                .color(t.text_muted)
                                .w(110.0)
                                .shrink(),
                        )
                        .child(col().grow(1.0).shrink().min_w(0.0).child(warning_col)),
                );
            }
            if !kind.is_backup() {
                success = success.child(note(k, t!("backup.result.refreshed")));
            }
            root = root.child(success);
        }
        JobPhase::Cancelled { kind, .. } => {
            root = root.child(
                row()
                    .key("backup-cancelled")
                    .role("status")
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .radius(t.radius_sm)
                    .border(1.0, t.border)
                    .fill(k.c.layer_02)
                    .px(12.0)
                    .py(9.0)
                    .child(
                        rune::icon(&ic::INFO, 15.0)
                            .color(t.text_muted)
                            .shrink()
                            .a11y_hidden(),
                    )
                    .child(
                        text(
                            if kind.is_backup() {
                                t!("backup.result.backup_cancelled")
                            } else {
                                t!("backup.result.restore_cancelled")
                            }
                            .to_string(),
                        )
                        .font(k.ty.ui)
                        .color(t.text),
                    ),
            );
        }
        JobPhase::Error { kind, error, .. } => {
            root = root
                .child(
                    row()
                        .key("backup-failed")
                        .gap(7.0)
                        .center_y()
                        .child(rune::icon(&ic::WARNING, 15.0).color(t.danger).a11y_hidden())
                        .child(
                            text(
                                if kind.is_backup() {
                                    t!("backup.result.backup_failed")
                                } else {
                                    t!("backup.result.restore_failed")
                                }
                                .to_string(),
                            )
                            .font(k.ty.ui_medium)
                            .color(t.danger),
                        ),
                )
                .child(crate::ui::error_box::error_details(
                    k,
                    error,
                    "backup-job-error",
                ));
        }
        _ => {}
    }
    if !s.backup.logs.is_empty() {
        root = root.child(log_panel(s, k));
    }
    root
}

fn log_panel(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let lines = &s.backup.logs;
    let capped = lines.len() >= BACKUP_LOG_LIMIT;
    let label = if capped {
        tn!(
            "backup.log.title_capped",
            lines.len(),
            limit = BACKUP_LOG_LIMIT
        )
    } else {
        tn!("backup.log.title", lines.len())
    };
    let open = s.backup.log_open;
    let toggle = row()
        .key("backup-log-toggle")
        .role("button")
        .label(label.clone())
        .shrink()
        .gap(4.0)
        .center_y()
        .px(4.0)
        .py(2.0)
        .radius(t.radius_sm)
        .hover_fill(t.hover)
        .cursor(Cursor::Pointer)
        .focusable(true)
        .on_press(|s: &mut AppState| s.backup_toggle_log())
        .child(
            rune::icon(
                if open {
                    &ic::CHEVRON_DOWN
                } else {
                    &ic::CHEVRON_RIGHT
                },
                13.0,
            )
            .color(t.text_muted)
            .a11y_hidden(),
        )
        .child(text(label).font(k.ty.text_small).color(t.text_muted));
    let mut panel = col()
        .key("backup-log-panel")
        .w_full()
        .shrink()
        .gap(5.0)
        .child(toggle);
    if open {
        let mut box_el = col()
            .key("backup-log")
            .role("log")
            .w_full()
            .h(190.0)
            .min_h(120.0)
            .shrink()
            .scroll(ScrollSpec::stick_bottom())
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .fill(k.c.bg_base)
            .px(10.0)
            .py(8.0);
        if lines.is_empty() {
            box_el = box_el.child(
                text(t!("backup.log.waiting").to_string())
                    .key("backup-log-empty")
                    .font(mono(k, 12.0))
                    .color(t.text_faint),
            );
        } else {
            let count = lines.len();
            let list = col()
                .key("backup-log-lines")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    count,
                    18.0,
                    |_s: &AppState, index| format!("backup-log-line-{index}").into(),
                    move |s: &AppState, index| {
                        let line = s.backup.logs.get(index).cloned().unwrap_or_default();
                        text(line).font(mono(k, 12.0)).color(t.text_muted).wrap()
                    },
                );
            box_el = box_el.child(list);
        }
        panel = panel.child(box_el);
    }
    panel
}

fn footer(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let running = s.backup.phase.running();
    let idle = s.backup.phase.idle();
    let mut row_el = row().key("backup-footer").w_full().gap(8.0).center_y();
    if running {
        let label = if s.backup.job_id.is_none() {
            t!("backup.footer.starting").to_string()
        } else if s.backup.tab == BackupDialogTab::Backup {
            t!("backup.footer.backup_running").to_string()
        } else {
            t!("backup.footer.restore_running").to_string()
        };
        row_el = row_el.child(
            text(label)
                .key("backup-footer-status")
                .role("status")
                .font(k.ty.text_small)
                .color(t.text_muted),
        );
        row_el = row_el.child(el().grow(1.0)).child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .icon(&ic::STOP)
                .disabled(s.backup.job_id.is_none() || s.backup.cancel_busy)
                .help(if s.backup.job_id.is_none() {
                    t!("backup.footer.cancel_waiting_help")
                } else {
                    t!("backup.footer.cancel_help")
                })
                .on_press(|s: &mut AppState| s.backup_cancel())
                .build(k)
                .key("backup-cancel"),
        );
        return row_el;
    }
    row_el = row_el.child(el().grow(1.0));
    if idle {
        row_el = row_el.child(
            Button::new(t!("common.action.close"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .disabled(s.backup.busy)
                .on_press(|s: &mut AppState| s.backup_close_requested())
                .build(k)
                .key("backup-close"),
        );
        if s.backup.tab == BackupDialogTab::Backup {
            let reason = backup_disabled_reason(s);
            let disabled = reason.is_some();
            row_el = row_el.child(
                Button::new(t!("backup.footer.create"))
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Large)
                    .icon(&ic::ARCHIVE)
                    .disabled(disabled)
                    .help(reason.unwrap_or_else(|| t!("backup.footer.create_help").to_string()))
                    .on_press(|s: &mut AppState, tx: &mut Tx| s.backup_begin_create(tx))
                    .build(k)
                    .key("backup-create"),
            );
        } else {
            let reason = restore_disabled_reason(s);
            let disabled = reason.is_some();
            row_el = row_el.child(
                Button::new(t!("backup.footer.restore"))
                    .variant(ButtonVariant::Danger)
                    .control_size(ControlSize::Large)
                    .icon(&ic::ARROW_UP)
                    .disabled(disabled)
                    .help(reason.unwrap_or_else(|| t!("backup.footer.restore_help").to_string()))
                    .on_press(|s: &mut AppState, _tx: &mut Tx| s.backup_restore_requested())
                    .build(k)
                    .key("backup-restore-submit"),
            );
        }
    } else {
        row_el = row_el.child(
            Button::new(t!("common.action.close"))
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.backup_close_requested())
                .build(k)
                .key("backup-close"),
        );
    }
    row_el
}

fn backup_disabled_reason(s: &AppState) -> Option<String> {
    if s.conn.active_session.is_none() {
        return Some(t!("backup.session.none").into());
    }
    if s.backup.tools_loading {
        return Some(t!("backup.tools.checking").into());
    }
    let ready = s
        .backup
        .tools_status
        .as_ref()
        .is_some_and(|status| status.pg_dump.is_some());
    if !ready {
        return Some(tf!("backup.footer.tool_missing", tool = "pg_dump"));
    }
    if s.backup.busy {
        return Some(t!("backup.footer.selecting").into());
    }
    None
}

fn restore_disabled_reason(s: &AppState) -> Option<String> {
    if s.conn.active_session.is_none() {
        return Some(t!("backup.session.none").into());
    }
    if s.backup_read_only_blocked() {
        return Some(t!("backup.restore.blocked_read_only").into());
    }
    let Some(picked) = s.backup.restore_picked.as_ref() else {
        return Some(t!("backup.footer.choose_first").into());
    };
    if s.backup.tools_loading {
        return Some(t!("backup.tools.checking").into());
    }
    let tool = restore_tool_for_format(picked.format);
    let ready = s
        .backup
        .tools_status
        .as_ref()
        .is_some_and(|status| tool.info(status).is_some());
    if !ready {
        return Some(tf!("backup.footer.tool_missing", tool = tool.label()));
    }
    if s.backup.busy {
        return Some(t!("backup.footer.selecting").into());
    }
    None
}

// ---------------------------------------------------------------------------
// Restore danger confirmation dialog
// ---------------------------------------------------------------------------

pub fn build_restore_confirm(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let Some(picked) = s.backup.restore_picked.as_ref() else {
        return;
    };
    let database = s.backup_database_name();
    let host = s.backup_host_name();
    let label = restore_source_label(picked);
    let size = format_bytes(picked.size_bytes.map(|bytes| bytes as f64));
    let plain = picked.format == app_core::dto::BackupFormat::Plain;
    let options_text = if plain {
        t!("backup.confirm.plain_note").to_string()
    } else {
        let applied = restore_options_for_format(
            picked.format,
            app_core::dto::RestoreOptions {
                clean: s.backup.clean,
                no_owner: s.backup.restore_no_owner,
                single_transaction: s.backup.single_transaction,
                exit_on_error: s.backup.stop_on_error,
            },
        );
        let mut parts: Vec<&str> = Vec::new();
        if applied.clean {
            parts.push(t!("backup.confirm.option_clean"));
        }
        if applied.no_owner {
            parts.push(t!("backup.confirm.option_no_owner"));
        }
        if applied.single_transaction {
            parts.push(t!("backup.confirm.option_single_transaction"));
        }
        parts.push(if applied.exit_on_error {
            t!("backup.confirm.option_stop")
        } else {
            t!("backup.confirm.option_continue")
        });
        tf!("backup.confirm.options", options = parts.join(", "))
    };
    let body = col()
        .key("backup-restore-confirm-body")
        .w_full()
        .gap(8.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_start()
                .child(
                    rune::icon(&ic::WARNING, 15.0)
                        .color(t.danger)
                        .shrink()
                        .a11y_hidden(),
                )
                .child(
                    text(tf!(
                        "backup.confirm.warning",
                        database = database,
                        host = host
                    ))
                    .key("backup-restore-confirm-warning")
                    .font(k.ty.body)
                    .color(t.text)
                    .wrap()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
                ),
        )
        .child(
            text(tf!(
                "backup.confirm.details",
                file = picked.file_name,
                format = label,
                size = size,
                options = options_text
            ))
            .key("backup-restore-confirm-details")
            .font(k.ty.ui_compact)
            .color(t.text_muted)
            .wrap(),
        );
    let footer = row()
        .key("backup-restore-confirm-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .child(
            Button::new(t!("common.action.cancel"))
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut AppState| s.backup_restore_confirm_cancelled())
                .build(k)
                .key("backup-restore-confirm-cancel"),
        )
        .child(
            Button::new(t!("backup.confirm.ok"))
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Large)
                .icon(&ic::WARNING)
                .help(t!("backup.confirm.ok_help"))
                .on_press(|s: &mut AppState| s.backup_confirm_restore())
                .build(k)
                .key("backup-restore-confirm-ok"),
        );
    Dialog::new("backup-restore-confirm", t!("backup.confirm.title"))
        .description(t!("backup.confirm.description"))
        .open(true)
        .width(560.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .on_close(|s: &mut AppState| s.backup_restore_confirm_cancelled())
        .child(body)
        .footer(footer)
        .build(k, layer);
}
