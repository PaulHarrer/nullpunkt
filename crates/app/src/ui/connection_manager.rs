//! Connection manager dialog (port of `ConnectionManager.tsx`, `ProfileForm.tsx`
//! and `ProfileList.tsx`), including the nested confirmation dialogs.

use db_core::{AccessMode, TabColor};
use rune::{Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Field, Kit, ListRow,
    RadioGroup, RadioItem, Select, SelectAppearance, SelectOption, Spinner, Switch, TextInput,
};
use rune_theme_opencode::icons as ic;

use crate::i18n::tab_color_label;
use crate::manager::{
    Busy, DisplayError, SshAuthKind, TestResult, db_kind_label, default_username,
    kind_default_port, kind_id, kind_options, ssl_mode_label, ssl_modes,
};
use crate::state::AppState;
use crate::tokens::{Tokens, format_ms, tab_color_style};
use crate::ui::{KIND_LOGO_SIZE, kind_logo};

const MONO_INPUT_SIZE: f32 = 13.0;

fn mono_input_style(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(MONO_INPUT_SIZE),
        line_height: k.text_size(18.0),
        ..k.ty.mono
    }
}

macro_rules! text_field {
    ($s:expr, $k:expr, $field:ident, $key:literal, $label:expr, $ph:expr, $err:expr, $hint:expr, $style:expr) => {{
        let error: Option<&String> = $err;
        let hint: Option<&str> = $hint;
        let input = TextInput::new(&$s.manager.draft.$field)
            .label($label)
            .placeholder($ph)
            .text_style($style)
            .width(None)
            .invalid(error.is_some())
            .on_edit(|s: &mut AppState| &mut s.manager.draft.$field)
            .on_submit(|s: &mut AppState, _tx| s.manager_connect())
            .build($k)
            .key($key);
        let mut field = Field::new().label($label).control(input);
        if let Some(error) = error {
            field = field.error(error.clone());
        } else if let Some(hint) = hint {
            field = field.suffix(hint);
        }
        field.build($k)
    }};
}

pub fn build_manager(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    // Select popups are overlays anchored above the modal dialog.
    let mut select_layer = Vec::new();

    let mut body = col().key("manager-body").w_full().grow(1.0).min_h(0.0);
    if let Some(error) = &s.conn.profiles_error {
        body = body.child(
            row()
                .key("manager-profiles-error")
                .w_full()
                .shrink()
                .px(16.0)
                .py(8.0)
                .child(error_details(
                    k,
                    &DisplayError::from_message(error.clone()),
                    "manager-profiles-error-details",
                )),
        );
    }

    let panes = row()
        .key("manager-panes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_stretch()
        .child(profile_list(s, k))
        .child(form_pane(s, k, &mut select_layer));
    body = body.child(panes);

    Dialog::new("manager", t!("manager.dialog.title"))
        .description(t!("manager.dialog.description"))
        .open(true)
        .close_label(t!("common.action.close"))
        .width(1040.0)
        .height(720.0)
        .layer_margin(32.0)
        .body_padded(false)
        .click_outside(false)
        .close_disabled(s.manager.busy.is_some())
        .on_close(|s: &mut AppState| s.request_manager_close())
        .child(body)
        .build(k, layer);

    // Keep select overlays above the manager dialog (but below any later
    // confirmation dialog).
    layer.extend(select_layer);
}

fn profile_list(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let c = &k.c;
    let exposed = s.mcp.status().exposed_profile_ids;
    let visible = s.manager.visible_profiles(&s.conn.profiles);

    let header = row()
        .key("manager-list-header")
        .w_full()
        .h(36.0)
        .shrink()
        .px(10.0)
        .center_y()
        .justify_between()
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            text(tf!("manager.list.heading", count = s.conn.profiles.len()))
                .font(t.micro)
                .color(t.text_faint),
        )
        .child(
            Button::new(t!("manager.list.new"))
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Small)
                .icon(&ic::PLUS)
                .disabled(s.manager.busy.is_some())
                .on_press(|s: &mut AppState| s.new_manager_profile())
                .build(k)
                .key("manager-new"),
        );

    let search = row()
        .key("manager-list-search")
        .w_full()
        .shrink()
        .px(10.0)
        .py(8.0)
        .child(
            TextInput::new(&s.manager.search)
                .label(t!("manager.list.filter_a11y"))
                .placeholder(t!("manager.list.filter_placeholder"))
                .width(None)
                .height(28.0)
                .leading_icon(&ic::MAGNIFYING_GLASS)
                .on_edit(|s: &mut AppState| &mut s.manager.search)
                .build(k)
                .key("manager-search")
                .shrink()
                .min_w(0.0),
        );

    let mut list = col()
        .key("manager-profile-list")
        .role("listbox")
        .label(t!("manager.list.profiles_a11y"))
        .w_full()
        .gap(2.0)
        .px(8.0)
        .py(6.0);

    if visible.is_empty() {
        let message = if s.conn.profiles.is_empty() {
            t!("manager.list.empty")
        } else {
            t!("manager.list.no_match")
        };
        list = list.child(
            text(message.to_string())
                .key("manager-list-empty")
                .w_full()
                .px(4.0)
                .py(8.0)
                .font(k.ty.body)
                .color(t.text_muted)
                .wrap(),
        );
    }

    for profile in visible {
        let id = profile.id;
        let selected = s.manager.selected_id == Some(id);
        let connected = s.conn.session_for_profile(id).is_some();
        let name = profile.name.clone();
        let subtitle = format!(
            "{}@{}:{}/{}",
            profile.username, profile.host, profile.port, profile.database
        );
        let subtitle_font = k.caption();
        let subtitle_color = t.text_muted;
        let mut row_el = ListRow::new(profile.name.clone())
            .key(format!("profile-row-{id}"))
            .control_size(ControlSize::Regular)
            .title_with(move |title_font, title_color| {
                col()
                    .key("profile-text")
                    .w_full()
                    .min_w(0.0)
                    .shrink()
                    .gap(2.0)
                    .child(
                        text(name)
                            .font(title_font)
                            .color(title_color)
                            .truncate()
                            .w_full()
                            .min_w(0.0),
                    )
                    .child(
                        text(subtitle)
                            .font(subtitle_font)
                            .color(subtitle_color)
                            .truncate()
                            .w_full()
                            .min_w(0.0),
                    )
            })
            .leading(kind_logo(
                profile.kind,
                KIND_LOGO_SIZE,
                if selected { t.text } else { t.icon_muted },
            ))
            .selected(selected)
            .on_press(move |s: &mut AppState| s.select_manager_profile(id));
        if connected {
            row_el = row_el.trailing_accessory(
                el().size(7.0, 7.0)
                    .radius(3.5)
                    .fill(t.success)
                    .help(t!("manager.list.connected_help"))
                    .key("profile-connected-dot"),
            );
        }
        if exposed.contains(&id) {
            row_el = row_el.trailing_accessory(
                Badge::new("MCP")
                    .variant(BadgeVariant::Accent)
                    .build(k)
                    .help(t!("manager.list.exposed_help")),
            );
        }
        if profile.read_only {
            row_el = row_el.trailing_accessory(
                Badge::new("RO")
                    .variant(BadgeVariant::Subtle)
                    .build(k)
                    .help(t!("manager.list.read_only_help")),
            );
        } else {
            row_el = row_el.trailing_accessory(
                Badge::new("RW")
                    .variant(BadgeVariant::Warning)
                    .build(k)
                    .help(t!("manager.list.read_write_help")),
            );
        }
        list = list.child(row_el.build(k));
    }

    let list_scroll = col()
        .key("manager-list-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(list);

    let footer = row()
        .key("manager-list-footer")
        .w_full()
        .shrink()
        .px(10.0)
        .py(6.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(
            text(t!("manager.list.legend").to_string())
                .font(k.ty.text_small)
                .color(t.text_faint),
        );

    col()
        .key("manager-list")
        .w(236.0)
        .shrink()
        .min_h(0.0)
        .fill(c.bg_base)
        .border_sides([0.0, 1.0, 0.0, 0.0], t.border)
        .child(header)
        .child(search)
        .child(list_scroll)
        .child(footer)
}

fn form_pane(s: &AppState, k: &'static Kit, select_layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let loading = !s.conn.profiles_loaded && s.conn.profiles.is_empty();

    let body = if loading {
        col()
            .key("manager-loading")
            .w_full()
            .grow(1.0)
            .center()
            .gap(8.0)
            .child(
                Spinner::new()
                    .size(k.text_size(14.0))
                    .color(t.icon_muted)
                    .build(k),
            )
            .child(
                text(t!("manager.form.loading").to_string())
                    .font(k.ty.body)
                    .color(t.text_muted),
            )
    } else {
        col()
            .key("manager-form-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(form_body(s, k, select_layer))
    };

    col()
        .key("manager-form-pane")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .min_h(0.0)
        .child(body)
        .child(form_footer(s, k))
}

fn micro(k: &'static Kit, label: &str) -> El {
    let t = Tokens::new(k);
    text(label.to_string()).font(t.micro).color(t.text_faint)
}

fn form_body(s: &AppState, k: &'static Kit, select_layer: &mut Vec<El>) -> El {
    let t = Tokens::new(k);
    let draft = &s.manager.draft;
    let errors = &s.manager.field_errors;
    let busy = s.manager.busy.is_some();
    let existing = !draft.is_new();
    let mono = mono_input_style(k);

    let mut root = col()
        .key("manager-form-body")
        .w_full()
        .gap(16.0)
        .px(16.0)
        .py(12.0);

    // Heading ----------------------------------------------------------------
    let mut heading = row()
        .key("pf-heading")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            text(
                if draft.is_new() {
                    t!("manager.form.title_new")
                } else {
                    t!("manager.form.title_edit")
                }
                .to_string(),
            )
            .font(TextStyle {
                size: k.text_size(14.0),
                weight: 600.0,
                line_height: k.text_size(20.0),
                ..k.ty.ui_medium
            })
            .color(t.text)
            .key("pf-heading-title"),
        )
        .child(
            Badge::new(if draft.is_new() {
                t!("manager.form.badge_draft")
            } else {
                t!("manager.form.badge_saved")
            })
            .variant(if draft.is_new() {
                BadgeVariant::Subtle
            } else {
                BadgeVariant::Neutral
            })
            .build(k)
            .key("pf-heading-state"),
        );
    if existing && draft.needs_save() {
        heading = heading.child(
            text(t!("manager.form.unsaved").to_string())
                .font(k.ty.ui_compact)
                .color(t.warning)
                .key("pf-heading-unsaved"),
        );
    }
    root = root.child(heading);

    // Messages ---------------------------------------------------------------
    let mut messages = col().key("pf-messages").w_full().gap(8.0);
    let mut has_messages = false;
    if let Some(error) = &s.manager.error {
        has_messages = true;
        messages = messages.child(error_details(k, error, "pf-error"));
        if error.kind == "sshHostKeyMismatch" {
            messages = messages.child(host_key_warning(s, k));
        }
    }
    if let Some(result) = &s.manager.test_result {
        has_messages = true;
        messages = messages.child(test_result_box(k, result));
    }
    if let Some(notice) = &s.manager.notice {
        has_messages = true;
        messages = messages.child(
            col()
                .key("pf-notice")
                .role("status")
                .w_full()
                .radius(t.radius_sm)
                .fill(k.c.layer_02)
                .border(1.0, t.border)
                .px(10.0)
                .py(6.0)
                .child(
                    text(notice.clone())
                        .font(k.ty.ui_compact)
                        .color(t.text_muted)
                        .wrap(),
                ),
        );
    }
    if has_messages {
        root = root.child(messages);
    }

    let mut fields = col().key("pf-fields").w_full().gap(16.0);

    // Connection -------------------------------------------------------------
    let mut section = col()
        .key("pf-section-connection")
        .w_full()
        .gap(8.0)
        .child(micro(k, t!("manager.section.connection")));
    let is_mysql = draft.kind == db_core::DbKind::MySql;
    let name_placeholder = if is_mysql {
        t!("manager.field.name_placeholder_mysql")
    } else {
        t!("manager.field.name_placeholder_postgres")
    };
    let name_field = text_field!(
        s,
        k,
        name,
        "pf-name",
        t!("manager.field.name_label"),
        name_placeholder,
        errors.name.as_ref(),
        None,
        k.ty.ui_compact
    );
    let tab_label_field = text_field!(
        s,
        k,
        tab_label,
        "pf-tab-label",
        t!("manager.field.tab_label_label"),
        t!("manager.field.tab_label_placeholder"),
        errors.tab_label.as_ref(),
        Some(t!("manager.field.tab_label_help")),
        k.ty.ui_compact
    );
    let tab_color_field = tab_color_field(s, k, select_layer);
    section = section.child(
        row()
            .key("pf-row-name")
            .w_full()
            .gap(12.0)
            .items_start()
            .child(col().grow(1.0).shrink().min_w(0.0).child(name_field))
            .child(col().w(180.0).shrink().child(tab_label_field))
            .child(col().w(150.0).shrink().child(tab_color_field)),
    );

    let icon_color = Tokens::new(k).icon_muted;
    let kind_select = Select::options("pf-kind", kind_select_options(s))
        .label(t!("manager.field.database_type_label"))
        .appearance(SelectAppearance::Field)
        .fill()
        .match_trigger_width()
        .current(Some(kind_id(draft.kind)))
        .option_leading(move |opt| {
            db_core::DbKind::ALL
                .into_iter()
                .find(|kind| kind_id(*kind) == opt.id)
                .map(|kind| kind_logo(kind, KIND_LOGO_SIZE, icon_color))
        })
        .open_state(&s.manager.kind_select, |s: &mut AppState| {
            &mut s.manager.kind_select
        })
        .on_choose(|s: &mut AppState, id: &str, _tx: &mut Tx| s.manager_kind_changed(id))
        .build(k, select_layer);
    let kind_select = row()
        .key("pf-kind")
        .w_full()
        .shrink()
        .min_w(0.0)
        .child(kind_select);
    let kind_field = Field::new()
        .label(t!("manager.field.database_type_label"))
        .control(kind_select)
        .build(k);
    let host_label = if draft.ssh_enabled {
        t!("manager.field.host_ssh_label")
    } else {
        t!("manager.field.host_label")
    };
    let host_field = text_field!(
        s,
        k,
        host,
        "pf-host",
        host_label,
        "localhost",
        errors.host.as_ref(),
        None,
        mono
    );
    let port_placeholder = kind_default_port(draft.kind, s.app_info.as_ref())
        .map(|p| p.to_string())
        .unwrap_or_else(|| "5432".to_string());
    let port_field = text_field!(
        s,
        k,
        port,
        "pf-port",
        t!("manager.field.port_label"),
        port_placeholder.as_str(),
        errors.port.as_ref(),
        None,
        mono
    );
    section = section.child(
        row()
            .key("pf-row-host")
            .w_full()
            .gap(12.0)
            .items_start()
            .child(col().w(150.0).shrink().child(kind_field))
            .child(col().grow(1.0).shrink().min_w(0.0).child(host_field))
            .child(col().w(92.0).shrink().child(port_field)),
    );

    let database_placeholder = if is_mysql {
        t!("manager.field.database_placeholder_mysql")
    } else {
        "postgres"
    };
    let database_hint: Option<&str> = is_mysql.then_some(t!("manager.field.database_help_mysql"));
    let database_field = text_field!(
        s,
        k,
        database,
        "pf-database",
        t!("manager.field.database_label"),
        database_placeholder,
        errors.database.as_ref(),
        database_hint,
        mono
    );
    let user_placeholder = default_username(draft.kind);
    let user_field = text_field!(
        s,
        k,
        username,
        "pf-user",
        t!("manager.field.user_label"),
        user_placeholder,
        errors.username.as_ref(),
        None,
        mono
    );
    section = section.child(
        row()
            .key("pf-row-db-user")
            .w_full()
            .gap(12.0)
            .items_start()
            .child(col().grow(1.0).shrink().min_w(0.0).child(database_field))
            .child(col().grow(1.0).shrink().min_w(0.0).child(user_field)),
    );
    section = section.child(password_field(s, k));
    fields = fields.child(section);

    // Security ---------------------------------------------------------------
    let mut security = col()
        .key("pf-section-security")
        .w_full()
        .gap(8.0)
        .child(micro(k, t!("manager.section.security")));
    let ssl_options: Vec<SelectOption> = ssl_modes()
        .iter()
        .map(|&mode| SelectOption::new(ssl_mode_label(mode), ssl_mode_label(mode)))
        .collect();
    let ssl_select = Select::options("pf-ssl", &ssl_options)
        .label(t!("manager.field.ssl_mode_label"))
        .appearance(SelectAppearance::Field)
        .fill()
        .match_trigger_width()
        .current(Some(ssl_mode_label(draft.ssl_mode)))
        .open_state(&s.manager.ssl_select, |s: &mut AppState| {
            &mut s.manager.ssl_select
        })
        .on_choose(|s: &mut AppState, id: &str, _tx: &mut Tx| s.manager_ssl_changed(id))
        .build(k, select_layer);
    let ssl_select = row()
        .key("pf-ssl")
        .w_full()
        .shrink()
        .min_w(0.0)
        .child(ssl_select);
    let ssl_field = Field::new()
        .label(t!("manager.field.ssl_mode_label"))
        .control(ssl_select)
        .build(k);
    let security_right = if draft.verify_root() {
        text_field!(
            s,
            k,
            root_cert_path,
            "pf-root-cert",
            t!("manager.field.root_cert_label"),
            r"C:\certs\ca.pem",
            Option::<&String>::None,
            Some(t!("manager.field.root_cert_help")),
            mono
        )
    } else {
        col()
            .key("pf-ssl-note")
            .w_full()
            .pt(k.text_size(22.0))
            .child(
                row()
                    .gap(4.0)
                    .items_start()
                    .child(
                        text(ssl_mode_label(draft.ssl_mode).to_string())
                            .font(mono)
                            .color(t.text_muted),
                    )
                    .child(
                        text(t!("manager.field.ssl_note_after").to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text_faint)
                            .wrap(),
                    ),
            )
    };
    security = security.child(
        row()
            .key("pf-row-ssl")
            .w_full()
            .gap(12.0)
            .items_start()
            .child(col().grow(1.0).shrink().min_w(0.0).child(ssl_field))
            .child(col().grow(1.0).shrink().min_w(0.0).child(security_right)),
    );
    fields = fields.child(security);

    // Access -----------------------------------------------------------------
    let mut access_head = row()
        .key("pf-access-heading")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(micro(k, t!("manager.section.access")));
    access_head = access_head.child(if draft.read_only {
        Badge::new(t!("manager.access.read_only"))
            .colors(Color::TRANSPARENT, t.accent, Some(k.alpha(t.accent, 0.55)))
            .build(k)
    } else {
        Badge::new(t!("manager.access.read_write"))
            .variant(BadgeVariant::Warning)
            .build(k)
    });
    let access_box = row()
        .key("pf-access-box")
        .w_full()
        .gap(16.0)
        .items_start()
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .px(10.0)
        .py(8.0)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(t!("manager.access.allow_writes").to_string())
                        .font(k.ty.ui_compact)
                        .color(t.text),
                )
                .child(
                    text(
                        if draft.read_only {
                            t!("manager.access.read_only_help")
                        } else {
                            t!("manager.access.writes_help")
                        }
                        .to_string(),
                    )
                    .font(k.ty.ui_compact)
                    .color(t.text_muted)
                    .wrap(),
                ),
        )
        .child(
            Switch::new(!draft.read_only)
                .label(t!("manager.access.allow_writes_a11y"))
                .hide_label()
                .disabled(busy)
                .on_toggle(|s: &mut AppState| s.manager_toggle_writes_requested())
                .build(k)
                .key("pf-allow-writes"),
        );
    fields = fields.child(
        col()
            .key("pf-section-access")
            .w_full()
            .gap(8.0)
            .child(access_head)
            .child(access_box),
    );

    // Timeouts ---------------------------------------------------------------
    let statement_field = text_field!(
        s,
        k,
        statement_timeout,
        "pf-stmt-timeout",
        t!("manager.field.statement_timeout_label"),
        "30000",
        errors.statement_timeout.as_ref(),
        Some(t!("manager.field.statement_timeout_help")),
        mono
    );
    let connect_field = text_field!(
        s,
        k,
        connect_timeout,
        "pf-connect-timeout",
        t!("manager.field.connect_timeout_label"),
        "10000",
        errors.connect_timeout.as_ref(),
        Some(t!("manager.field.connect_timeout_help")),
        mono
    );
    fields = fields.child(
        col()
            .key("pf-section-timeouts")
            .w_full()
            .gap(8.0)
            .child(micro(k, t!("manager.section.timeouts")))
            .child(
                row()
                    .key("pf-row-timeouts")
                    .w_full()
                    .gap(12.0)
                    .items_start()
                    .child(col().grow(1.0).shrink().min_w(0.0).child(statement_field))
                    .child(col().grow(1.0).shrink().min_w(0.0).child(connect_field)),
            ),
    );

    // SSH tunnel -------------------------------------------------------------
    let mut ssh = col()
        .key("pf-section-ssh")
        .w_full()
        .gap(8.0)
        .child(micro(k, t!("manager.section.ssh")));
    ssh = ssh.child(
        row()
            .key("pf-ssh-toggle-box")
            .w_full()
            .gap(16.0)
            .items_start()
            .radius(t.radius_sm)
            .border(1.0, t.border)
            .px(10.0)
            .py(8.0)
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text(t!("manager.ssh.use").to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text),
                    )
                    .child(
                        text(t!("manager.ssh.use_help").to_string())
                            .font(k.ty.ui_compact)
                            .color(t.text_muted)
                            .wrap(),
                    ),
            )
            .child(
                Switch::new(draft.ssh_enabled)
                    .label(t!("manager.ssh.use_a11y"))
                    .hide_label()
                    .disabled(busy)
                    .on_toggle(|s: &mut AppState| {
                        s.manager.draft.ssh_enabled = !s.manager.draft.ssh_enabled;
                    })
                    .build(k)
                    .key("pf-ssh-enabled"),
            ),
    );
    if draft.ssh_enabled {
        let ssh_host_field = text_field!(
            s,
            k,
            ssh_host,
            "pf-ssh-host",
            t!("manager.ssh.host_label"),
            "bastion.example.com",
            errors.ssh_host.as_ref(),
            None,
            mono
        );
        let ssh_port_field = text_field!(
            s,
            k,
            ssh_port,
            "pf-ssh-port",
            t!("manager.ssh.port_label"),
            "22",
            errors.ssh_port.as_ref(),
            None,
            mono
        );
        let ssh_user_field = text_field!(
            s,
            k,
            ssh_username,
            "pf-ssh-user",
            t!("manager.ssh.username_label"),
            "deploy",
            errors.ssh_username.as_ref(),
            None,
            mono
        );
        ssh = ssh.child(
            row()
                .key("pf-row-ssh-host")
                .w_full()
                .gap(12.0)
                .items_start()
                .child(col().grow(1.0).shrink().min_w(0.0).child(ssh_host_field))
                .child(col().w(92.0).shrink().child(ssh_port_field))
                .child(col().grow(1.0).shrink().min_w(0.0).child(ssh_user_field)),
        );

        let auth_group = RadioGroup::new()
            .label(t!("manager.ssh.authentication_a11y"))
            .horizontal()
            .gap(16.0)
            .item(
                RadioItem::new(
                    t!("manager.ssh.auth_private_key"),
                    draft.ssh_auth == SshAuthKind::PrivateKey,
                )
                .key("pf-ssh-auth-privateKey")
                .on_select(|s: &mut AppState| {
                    s.manager.draft.ssh_auth = SshAuthKind::PrivateKey;
                }),
            )
            .item(
                RadioItem::new(
                    t!("manager.ssh.auth_password"),
                    draft.ssh_auth == SshAuthKind::Password,
                )
                .key("pf-ssh-auth-password")
                .on_select(|s: &mut AppState| {
                    s.manager.draft.ssh_auth = SshAuthKind::Password;
                }),
            )
            .key("pf-ssh-auth")
            .build(k);
        ssh = ssh.child(auth_group);

        if draft.ssh_auth == SshAuthKind::PrivateKey {
            let key_error = errors.ssh_key_path.as_deref();
            let key_input = TextInput::new(&draft.ssh_key_path)
                .label(t!("manager.ssh.key_path_label"))
                .placeholder(t!("manager.ssh.key_path_placeholder"))
                .text_style(mono)
                .width(None)
                .invalid(key_error.is_some())
                .on_edit(|s: &mut AppState| &mut s.manager.draft.ssh_key_path)
                .on_submit(|s: &mut AppState, _tx| s.manager_connect())
                .build(k)
                .key("pf-ssh-key-path");
            let browse = Button::new(if s.manager.browsing_key {
                t!("manager.ssh.browsing")
            } else {
                t!("common.action.browse")
            })
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .disabled(busy || s.manager.browsing_key)
            .on_press(|s: &mut AppState, tx: &mut Tx| s.manager_browse_key(tx))
            .build(k)
            .key("pf-ssh-browse");
            let mut field = Field::new()
                .label(t!("manager.ssh.key_path_label"))
                .control(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_start()
                        .child(col().grow(1.0).shrink().min_w(0.0).child(key_input))
                        .child(browse),
                );
            if let Some(error) = key_error {
                field = field.error(error.to_string());
            } else {
                field = field.suffix(t!("manager.ssh.key_formats_help"));
            }
            ssh = ssh.child(field.build(k).key("pf-ssh-key-field"));
        }
        ssh = ssh.child(ssh_secret_field(s, k).key("pf-ssh-secret-field"));
    }
    fields = fields.child(ssh);

    // Connected session ------------------------------------------------------
    if let Some(section_el) = connected_session_section(s, k) {
        fields = fields.child(section_el);
    }

    root = root.child(fields);
    root
}

fn kind_select_options(s: &AppState) -> Vec<SelectOption> {
    kind_options(s.app_info.as_ref())
        .into_iter()
        .map(|entry| {
            let mut label = db_kind_label(entry.kind).to_string();
            if !entry.available {
                label = tf!("manager.kind.planned", kind = label);
            }
            SelectOption::new(kind_id(entry.kind), label).disabled(!entry.available)
        })
        .collect()
}

/// Tab chip colour picker; disabled while there is no tab label to colour.
fn tab_color_field(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let draft = &s.manager.draft;
    let unlabelled = draft.tab_label.text.trim().is_empty();
    let dark = k.dark;
    let dot = move |color: TabColor| {
        el().size(10.0, 10.0)
            .radius(5.0)
            .fill(tab_color_style(color, dark).dot)
    };
    let options: Vec<SelectOption> =
        std::iter::once(SelectOption::new("none", t!("manager.tab_color.none")))
            .chain(
                TabColor::ALL
                    .into_iter()
                    .map(|color| SelectOption::new(color.id(), tab_color_label(color))),
            )
            .collect();
    let mut select = Select::options("pf-tab-color", &options)
        .label(t!("manager.tab_color.label"))
        .appearance(SelectAppearance::Field)
        .fill()
        .match_trigger_width()
        .current(Some(draft.tab_color.map_or("none", TabColor::id)))
        .option_leading(move |opt| {
            TabColor::ALL
                .into_iter()
                .find(|color| color.id() == opt.id)
                .map(dot)
        })
        .max_height(k.text_size(290.0))
        .disabled(unlabelled)
        .open_state(&s.manager.tab_color_select, |s: &mut AppState| {
            &mut s.manager.tab_color_select
        })
        .on_choose(|s: &mut AppState, id: &str, _tx: &mut Tx| s.manager_tab_color_changed(id));
    if let Some(color) = draft.tab_color {
        select = select.leading(dot(color));
    }
    let select = row()
        .key("pf-tab-color")
        .w_full()
        .shrink()
        .min_w(0.0)
        .child(select.build(k, layer));
    let mut field = Field::new()
        .label(t!("manager.tab_color.label"))
        .control(select);
    if unlabelled {
        field = field.suffix(t!("manager.tab_color.needs_label"));
    }
    field.build(k)
}

fn password_field(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let draft = &s.manager.draft;
    let existing = !draft.is_new();
    let busy = s.manager.busy.is_some();
    let placeholder = if existing {
        t!("manager.secret.stored_placeholder")
    } else {
        t!("manager.secret.optional_placeholder")
    };
    let input = TextInput::new(&draft.password)
        .label(t!("manager.field.password_label"))
        .placeholder(placeholder)
        .secure()
        .width(None)
        .on_edit(|s: &mut AppState| &mut s.manager.draft.password)
        .on_change(|s: &mut AppState, _tx| s.manager.draft.on_password_changed())
        .on_submit(|s: &mut AppState, _tx| s.manager_connect())
        .build(k)
        .key("pf-password");
    let mut input_row = row()
        .w_full()
        .gap(6.0)
        .items_start()
        .child(col().grow(1.0).shrink().min_w(0.0).child(input));
    if existing {
        if !draft.password_cleared {
            input_row = input_row.child(
                Button::new(t!("manager.secret.clear_stored"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .disabled(busy)
                    .on_press(|s: &mut AppState| s.manager.draft.clear_stored_password())
                    .build(k)
                    .key("pf-clear-password"),
            );
        } else {
            input_row = input_row.child(
                Button::new(t!("manager.secret.undo"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .disabled(busy)
                    .on_press(|s: &mut AppState| s.manager.draft.undo_clear_password())
                    .build(k)
                    .key("pf-undo-password"),
            );
        }
    }
    let field = Field::new()
        .label(t!("manager.field.password_label"))
        .control(input_row)
        .suffix(t!("manager.secret.cleared_help"))
        .build(k);
    if existing && draft.password_cleared {
        col()
            .key("pf-password-block")
            .w_full()
            .gap(4.0)
            .child(field)
            .child(
                text(t!("manager.secret.password_removal").to_string())
                    .font(k.ty.ui_compact)
                    .color(t.warning)
                    .wrap(),
            )
    } else {
        field
    }
}

fn ssh_secret_field(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let draft = &s.manager.draft;
    let existing = !draft.is_new();
    let busy = s.manager.busy.is_some();
    let label = if draft.ssh_auth == SshAuthKind::PrivateKey {
        t!("manager.ssh.passphrase_label")
    } else {
        t!("manager.ssh.password_label")
    };
    let placeholder = if existing {
        t!("manager.secret.stored_placeholder")
    } else {
        t!("manager.secret.optional_placeholder")
    };
    let input = TextInput::new(&draft.ssh_secret)
        .label(label)
        .placeholder(placeholder)
        .secure()
        .width(None)
        .on_edit(|s: &mut AppState| &mut s.manager.draft.ssh_secret)
        .on_change(|s: &mut AppState, _tx| s.manager.draft.on_ssh_secret_changed())
        .on_submit(|s: &mut AppState, _tx| s.manager_connect())
        .build(k)
        .key("pf-ssh-secret");
    let mut input_row = row()
        .w_full()
        .gap(6.0)
        .items_start()
        .child(col().grow(1.0).shrink().min_w(0.0).child(input));
    if existing {
        if !draft.ssh_secret_cleared {
            input_row = input_row.child(
                Button::new(t!("manager.secret.clear_stored"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .disabled(busy)
                    .on_press(|s: &mut AppState| s.manager.draft.clear_stored_ssh_secret())
                    .build(k)
                    .key("pf-clear-ssh-secret"),
            );
        } else {
            input_row = input_row.child(
                Button::new(t!("manager.secret.undo"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .disabled(busy)
                    .on_press(|s: &mut AppState| s.manager.draft.undo_clear_ssh_secret())
                    .build(k)
                    .key("pf-undo-ssh-secret"),
            );
        }
    }
    let field = Field::new()
        .label(label)
        .control(input_row)
        .suffix(t!("manager.secret.cleared_help"))
        .build(k);
    if existing && draft.ssh_secret_cleared {
        col()
            .key("pf-ssh-secret-block")
            .w_full()
            .gap(4.0)
            .child(field)
            .child(
                text(t!("manager.secret.ssh_removal").to_string())
                    .font(k.ty.ui_compact)
                    .color(t.warning)
                    .wrap(),
            )
    } else {
        field
    }
}

fn connected_session_section(s: &AppState, k: &'static Kit) -> Option<El> {
    let t = Tokens::new(k);
    let profile_id = s.manager.selected_id?;
    let sessions: Vec<_> = s
        .conn
        .sessions
        .iter()
        .filter(|session| session.profile_id == profile_id)
        .cloned()
        .collect();
    if sessions.is_empty() {
        return None;
    }
    let mut box_col = col()
        .key("pf-connected-session")
        .w_full()
        .gap(8.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .px(10.0)
        .py(8.0);
    for session in sessions {
        let session_id = session.session_id;
        let read_only = session.access_mode == AccessMode::ReadOnly;
        let mut access_btn = Button::new(if read_only {
            t!("manager.session.read_only_button")
        } else {
            t!("manager.session.read_write_button")
        })
        .variant(if read_only {
            ButtonVariant::Outline
        } else {
            ButtonVariant::Warning
        })
        .control_size(ControlSize::Small)
        .disabled(s.conn.access_pending)
        .on_press(move |s: &mut AppState| s.toggle_session_access_mode(session_id));
        access_btn = access_btn.help(if read_only {
            t!("manager.session.read_only_help")
        } else {
            t!("manager.session.read_write_help")
        });
        let access_btn = access_btn
            .build(k)
            .key(format!("session-access-{session_id}"));
        let disconnect = Button::new(t!("common.action.disconnect"))
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut AppState| s.disconnect_session(session_id))
            .build(k)
            .key(format!("session-disconnect-{session_id}"));
        box_col = box_col.child(
            row()
                .key(format!("session-row-{session_id}"))
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    kind_logo(session.kind, KIND_LOGO_SIZE, t.accent)
                        .key(format!("session-row-logo-{session_id}")),
                )
                .child(
                    text(format!(
                        "{}@{} · v{}",
                        session.server_info.user,
                        session.server_info.database,
                        session.server_info.version
                    ))
                    .font(k.ty.ui_compact)
                    .color(t.text_muted)
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
                )
                .child(access_btn)
                .child(disconnect),
        );
    }

    if s.manager.session_timeout_for.is_some() {
        let pending = s.manager.session_timeout_pending;
        let timeout_input = TextInput::new(&s.manager.session_timeout)
            .label(t!("manager.session.timeout_label"))
            .placeholder("30000")
            .text_style(mono_input_style(k))
            .width(None)
            .on_edit(|s: &mut AppState| &mut s.manager.session_timeout)
            .on_submit(|s: &mut AppState, _tx| s.manager_apply_session_timeout())
            .build(k)
            .key("session-timeout");
        let apply = Button::new(if pending {
            t!("manager.session.applying")
        } else {
            t!("common.action.apply")
        })
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .disabled(pending)
        .on_press(|s: &mut AppState| s.manager_apply_session_timeout())
        .build(k)
        .key("session-timeout-apply");
        box_col = box_col.child(
            row()
                .key("session-timeout-row")
                .w_full()
                .gap(8.0)
                .items_start()
                .child(
                    col().grow(1.0).shrink().min_w(0.0).child(
                        Field::new()
                            .label(t!("manager.session.timeout_label"))
                            .control(
                                row()
                                    .w_full()
                                    .gap(6.0)
                                    .items_start()
                                    .child(col().grow(1.0).shrink().min_w(0.0).child(timeout_input))
                                    .child(apply),
                            )
                            .suffix(t!("manager.session.timeout_help"))
                            .build(k),
                    ),
                ),
        );
    }
    if let Some(error) = &s.manager.session_timeout_error {
        box_col = box_col.child(error_details(k, error, "session-timeout-error"));
    }
    if let Some(notice) = &s.manager.session_timeout_notice {
        box_col = box_col.child(
            text(notice.clone())
                .key("session-timeout-notice")
                .role("status")
                .font(k.ty.text_small)
                .color(t.success)
                .wrap(),
        );
    }

    Some(
        col()
            .key("pf-section-sessions")
            .w_full()
            .gap(8.0)
            .child(micro(k, t!("manager.section.session")))
            .child(box_col),
    )
}

fn host_key_warning(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let c = &k.c;
    let mut warning = col()
        .key("host-key-warning")
        .role("alert")
        .w_full()
        .gap(6.0)
        .radius(t.radius_sm)
        .fill(c.warning.bg)
        .border(1.0, k.alpha(c.warning.fg, 0.5))
        .px(10.0)
        .py(8.0)
        .child(
            text(t!("manager.host_key.warning").to_string())
                .font(k.ty.ui_compact)
                .color(t.warning)
                .wrap(),
        );
    if s.manager.host_key_forgotten {
        warning = warning.child(
            text(t!("manager.host_key.removed").to_string())
                .key("host-key-forgotten")
                .role("status")
                .font(k.ty.ui_compact)
                .color(t.warning)
                .wrap(),
        );
    } else {
        let mut row_el = row().gap(8.0).center_y().child(
            Button::new(t!("manager.host_key.forget"))
                .variant(ButtonVariant::Warning)
                .control_size(ControlSize::Small)
                .disabled(s.manager.forgetting_host_key)
                .on_press(|s: &mut AppState| s.manager_forget_host_key())
                .build(k)
                .key("forget-host-key"),
        );
        if s.manager.forgetting_host_key {
            row_el = row_el.child(
                Spinner::new()
                    .size(k.text_size(12.0))
                    .color(t.icon_muted)
                    .build(k),
            );
        }
        warning = warning.child(row_el);
    }
    if let Some(error) = &s.manager.host_key_forget_error {
        warning = warning.child(
            text(error.summary())
                .key("host-key-forget-error")
                .font(k.ty.ui_compact)
                .color(t.danger)
                .wrap(),
        );
    }
    warning
}

fn test_result_box(k: &'static Kit, result: &TestResult) -> El {
    let t = Tokens::new(k);
    let c = &k.c;
    col()
        .key("pf-test-result")
        .role("status")
        .w_full()
        .radius(t.radius_sm)
        .fill(c.success.bg)
        .border(1.0, k.alpha(c.success.fg, 0.5))
        .px(10.0)
        .py(6.0)
        .child(
            row()
                .gap(6.0)
                .items_start()
                .wrap()
                .child(
                    text(t!("common.action.ok").to_string())
                        .font(TextStyle {
                            size: k.text_size(12.0),
                            line_height: k.text_size(18.0),
                            tracking: 0.7,
                            weight: 520.0,
                            ..k.ty.mono
                        })
                        .color(t.success),
                )
                .child(
                    text(tf!(
                        "manager.test.summary",
                        kind = db_kind_label(result.kind),
                        version = result.version,
                        user = result.user,
                        database = result.database,
                        latency = format_ms(Some(result.latency_ms))
                    ))
                    .font(k.ty.ui_compact)
                    .color(t.success)
                    .wrap(),
                ),
        )
}

fn error_details(k: &'static Kit, error: &DisplayError, key: &str) -> El {
    let t = Tokens::new(k);
    let c = &k.c;
    let mut col_el = col()
        .key(key)
        .role("alert")
        .w_full()
        .gap(2.0)
        .radius(t.radius_sm)
        .fill(c.danger.bg)
        .border(1.0, k.alpha(c.danger.fg, 0.5))
        .px(10.0)
        .py(6.0)
        .child(
            row()
                .gap(6.0)
                .items_start()
                .child(
                    text(error.kind_label().to_string())
                        .font(TextStyle {
                            size: k.text_size(12.0),
                            line_height: k.text_size(18.0),
                            tracking: 0.7,
                            weight: 520.0,
                            ..k.ty.mono
                        })
                        .color(t.danger),
                )
                .child(
                    text(error.message.clone())
                        .font(k.ty.ui_compact)
                        .color(t.danger)
                        .wrap()
                        .min_w(0.0)
                        .grow(1.0)
                        .shrink(),
                ),
        );
    if let Some(code) = &error.code {
        col_el = col_el.child(
            text(tf!("manager.error.code", code = code))
                .font(t.numeric)
                .color(t.danger)
                .wrap(),
        );
    }
    if let Some(detail) = error.detail.as_deref().filter(|d| !d.is_empty()) {
        col_el = col_el.child(
            text(detail.to_string())
                .font(k.ty.ui_compact)
                .color(t.danger)
                .wrap(),
        );
    }
    if let Some(hint) = error.hint.as_deref().filter(|h| !h.is_empty()) {
        col_el = col_el.child(
            text(tf!("manager.error.hint", hint = hint))
                .font(k.ty.ui_compact)
                .color(t.danger)
                .wrap(),
        );
    }
    col_el
}

fn form_footer(s: &AppState, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let draft = &s.manager.draft;
    let busy = s.manager.busy;
    let mut left = row().gap(8.0).center_y();
    if !draft.is_new() {
        left = left.child(
            Button::new(t!("common.action.delete"))
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Large)
                .icon(&ic::TRASH)
                .disabled(busy.is_some())
                .on_press(|s: &mut AppState| s.manager_delete_requested())
                .build(k)
                .key("pf-delete"),
        );
    }
    left = left.child(
        Button::new(if busy == Some(Busy::Test) {
            t!("manager.footer.testing")
        } else {
            t!("manager.footer.test")
        })
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Large)
        .disabled(busy.is_some())
        .on_press(|s: &mut AppState| s.manager_test())
        .build(k)
        .key("pf-test"),
    );
    left = left.child(
        Button::new(if busy == Some(Busy::Save) {
            t!("manager.footer.saving")
        } else {
            t!("common.action.save")
        })
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Large)
        .disabled(busy.is_some())
        .on_press(|s: &mut AppState| s.manager_save())
        .build(k)
        .key("pf-save"),
    );
    if busy.is_some() {
        left = left.child(
            Spinner::new()
                .size(k.text_size(13.0))
                .color(t.icon_muted)
                .build(k)
                .key("pf-busy-spinner"),
        );
    }

    let status_text = if draft.is_new() {
        Some((t!("manager.footer.draft_status"), t.text_faint))
    } else if draft.needs_save() {
        Some((t!("manager.form.unsaved"), t.warning))
    } else {
        None
    };
    let mut footer = row()
        .key("pf-footer")
        .w_full()
        .shrink()
        .px(16.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
        .child(left.key("pf-footer-left"))
        .child(el().key("pf-footer-spacer").grow(1.0));
    if let Some((label, color)) = status_text {
        footer = footer.child(
            text(label.to_string())
                .key("pf-status")
                .font(k.ty.ui_compact)
                .color(color),
        );
    }
    footer = footer.child(
        Button::new(if busy == Some(Busy::Connect) {
            t!("manager.footer.connecting")
        } else {
            t!("common.action.connect")
        })
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Large)
        .disabled(busy.is_some())
        .on_press(|s: &mut AppState| s.manager_connect())
        .build(k)
        .key("pf-connect"),
    );
    footer
}

// ---------------------------------------------------------------------------
// Confirmation dialogs
// ---------------------------------------------------------------------------

fn confirm_footer(buttons: Vec<El>) -> El {
    row()
        .key("confirm-footer")
        .w_full()
        .gap(8.0)
        .justify_end()
        .children(buttons)
}

pub fn build_confirm_discard(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let _ = s;
    let t = Tokens::new(k);
    let body = col().key("confirm-discard-body").w_full().gap(8.0).child(
        text(t!("manager.confirm_discard.body").to_string())
            .font(k.ty.body)
            .color(t.text_muted)
            .wrap(),
    );
    let footer = confirm_footer(vec![
        Button::new(t!("manager.confirm_discard.keep_editing"))
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut AppState| s.manager_confirm_discard_cancelled())
            .build(k)
            .key("confirm-keep-editing"),
        Button::new(t!("common.action.discard"))
            .variant(ButtonVariant::Danger)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut AppState| s.manager_confirm_discard_accepted())
            .build(k)
            .key("confirm-discard"),
    ]);
    Dialog::new("confirm-discard", t!("manager.confirm_discard.title"))
        .open(true)
        .width(420.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .close_button(false)
        .on_close(|s: &mut AppState| s.manager_confirm_discard_cancelled())
        .child(body)
        .footer(footer)
        .build(k, layer);
}

pub fn build_confirm_writes(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let _ = s;
    let t = Tokens::new(k);
    let body = col().key("confirm-writes-body").w_full().gap(8.0).child(
        text(t!("manager.access.writes_help").to_string())
            .font(k.ty.body)
            .color(t.text_muted)
            .wrap(),
    );
    let footer = confirm_footer(vec![
        Button::new(t!("common.action.cancel"))
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut AppState| s.manager_confirm_writes_cancelled())
            .build(k)
            .key("confirm-writes-cancel"),
        Button::new(t!("manager.confirm_writes.allow"))
            .variant(ButtonVariant::Warning)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut AppState| s.manager_confirm_writes_accepted())
            .build(k)
            .key("confirm-writes-allow"),
    ]);
    Dialog::new("confirm-writes", t!("manager.confirm_writes.title"))
        .open(true)
        .width(420.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .close_button(false)
        .on_close(|s: &mut AppState| s.manager_confirm_writes_cancelled())
        .child(body)
        .footer(footer)
        .build(k, layer);
}

pub fn build_confirm_delete(s: &AppState, k: &'static Kit, layer: &mut Vec<El>) {
    let t = Tokens::new(k);
    let name = s
        .manager
        .draft
        .saved()
        .map(|profile| profile.name.clone())
        .unwrap_or_default();
    let busy = s.manager.busy == Some(Busy::Delete);
    let body = col().key("confirm-delete-body").w_full().gap(8.0).child(
        text(tf!("manager.confirm_delete.body", name = name))
            .font(k.ty.body)
            .color(t.text_muted)
            .wrap(),
    );
    let mut footer_buttons = vec![
        Button::new(t!("common.action.cancel"))
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Large)
            .disabled(busy)
            .on_press(|s: &mut AppState| s.manager_confirm_delete_cancelled())
            .build(k)
            .key("confirm-delete-cancel"),
        Button::new(if busy {
            t!("manager.confirm_delete.deleting")
        } else {
            t!("manager.confirm_delete.confirm")
        })
        .variant(ButtonVariant::Danger)
        .control_size(ControlSize::Large)
        .disabled(busy)
        .on_press(|s: &mut AppState| s.manager_confirm_delete_accepted())
        .build(k)
        .key("confirm-delete-confirm"),
    ];
    if busy {
        footer_buttons.push(
            Spinner::new()
                .size(k.text_size(13.0))
                .color(t.icon_muted)
                .build(k),
        );
    }
    let footer = confirm_footer(footer_buttons);
    Dialog::new("confirm-delete", t!("manager.confirm_delete.title"))
        .open(true)
        .width(440.0)
        .fit()
        .body_padded(true)
        .click_outside(false)
        .close_button(false)
        .close_disabled(busy)
        .on_close(|s: &mut AppState| s.manager_confirm_delete_cancelled())
        .child(body)
        .footer(footer)
        .build(k, layer);
}
