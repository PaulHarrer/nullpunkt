//! Structure tab view (port of `StructureTab.tsx`): relation header, column
//! list, indexes and foreign keys, with selectable text and copy actions.

use db_core::{ColumnInfo, ForeignKeyInfo, IndexInfo, TableRef, TableSchema};
use rune::{Align, El, ScrollSpec, TextStyle, Tx, col, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    Link, LinkUnderline, LinkVariant, Spinner,
};
use rune_theme_opencode::icons as ic;

use crate::state::AppState;
use crate::tabs::{Tab, TabKind};
use crate::tokens::{KEY_ROUND, TABLE, Tokens, format_compact, table_kind_label};
use crate::ui::error_box::error_details;

fn body_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(13.0),
        line_height: k.text_size(18.0),
        ..k.ty.mono
    }
}

fn small_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(12.0),
        line_height: k.text_size(17.0),
        ..k.ty.mono
    }
}

fn head_font(k: &Kit) -> TextStyle {
    TextStyle {
        size: k.text_size(11.0),
        weight: 600.0,
        line_height: k.text_size(14.0),
        tracking: 0.6,
        ..k.ty.mono
    }
}

#[derive(Clone, Copy)]
enum Width {
    Fixed(f32),
    Flex(f32),
}

struct ColDef {
    title: &'static str,
    width: Width,
    align: Align,
}

fn def(title: &'static str, width: Width) -> ColDef {
    ColDef {
        title,
        width,
        align: Align::Start,
    }
}

enum BodyCell {
    Text {
        text: String,
        small: bool,
        faint: bool,
        muted: bool,
        wrap: bool,
        help: Option<String>,
    },
    El(El),
}

impl BodyCell {
    fn text(value: impl Into<String>) -> Self {
        BodyCell::Text {
            text: value.into(),
            small: false,
            faint: false,
            muted: false,
            wrap: false,
            help: None,
        }
    }
    fn faint(value: impl Into<String>) -> Self {
        BodyCell::Text {
            text: value.into(),
            small: true,
            faint: true,
            muted: true,
            wrap: false,
            help: None,
        }
    }
    fn muted(value: impl Into<String>) -> Self {
        BodyCell::Text {
            text: value.into(),
            small: true,
            faint: false,
            muted: true,
            wrap: false,
            help: None,
        }
    }
    fn wrap(mut self) -> Self {
        if let BodyCell::Text { wrap, .. } = &mut self {
            *wrap = true;
        }
        self
    }
    fn with_help(mut self, help: String) -> Self {
        if let BodyCell::Text { help: slot, .. } = &mut self {
            *slot = Some(help);
        }
        self
    }
}

fn width_el(mut el: El, width: Width, align: Align) -> El {
    el = match width {
        Width::Fixed(w) => el.w(w),
        Width::Flex(weight) => el.w(0.0).grow(weight).shrink().min_w(0.0),
    };
    match align {
        Align::End => el.justify_end(),
        Align::Center => el.justify_center(),
        Align::Start => el,
    }
}

fn render_table(key: &str, cols: &[ColDef], rows: Vec<Vec<BodyCell>>, k: &'static Kit) -> El {
    let t = Tokens::new(k);
    let mut header = row()
        .key(format!("{key}-header"))
        .w_full()
        .h(28.0)
        .shrink()
        .fill(k.c.layer_02)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border_strong);
    for col_def in cols {
        header = header.child(width_el(
            row().h_full().px(8.0).center_y().child(
                text(col_def.title.to_string())
                    .font(head_font(k))
                    .color(t.text_faint),
            ),
            col_def.width,
            col_def.align,
        ));
    }
    let mut body = col().w_full().min_w(0.0);
    for cells in rows {
        let mut line = row()
            .w_full()
            .min_w(0.0)
            .items_start()
            .border_sides([1.0, 0.0, 0.0, 0.0], t.border)
            .hover(k.c.hover);
        for (index, cell) in cells.into_iter().enumerate() {
            let Some(col_def) = cols.get(index) else {
                continue;
            };
            let content = match cell {
                BodyCell::Text {
                    text: value,
                    small,
                    faint,
                    muted,
                    wrap,
                    help,
                } => {
                    let color = if faint {
                        t.text_faint
                    } else if muted {
                        t.text_muted
                    } else {
                        t.text
                    };
                    let mut txt = text(value.clone())
                        .font(if small { small_font(k) } else { body_font(k) })
                        .color(color)
                        .selectable(true)
                        .min_w(0.0)
                        .shrink();
                    if wrap {
                        txt = txt.wrap();
                    } else {
                        txt = txt.truncate();
                    }
                    if let Some(help) = help {
                        txt = txt.help(help);
                    } else if !wrap && value.chars().count() > 48 {
                        txt = txt.help(value);
                    }
                    txt
                }
                BodyCell::El(el) => el,
            };
            line = line.child(width_el(
                row()
                    .px(8.0)
                    .py(6.0)
                    .min_w(0.0)
                    .shrink()
                    .items_start()
                    .child(content),
                col_def.width,
                col_def.align,
            ));
        }
        body = body.child(line);
    }
    col()
        .key(key)
        .w_full()
        .min_w(0.0)
        .radius(t.radius_sm)
        .border(1.0, t.border)
        .clip_rounded(t.radius_sm)
        .child(header)
        .child(body)
}

fn section_header(
    title: &str,
    copy_help: &'static str,
    count: usize,
    extra: Option<El>,
    copy_key: &'static str,
    copy_text: String,
    k: &'static Kit,
) -> El {
    let t = Tokens::new(k);
    let copy_button = Button::new(t!("common.action.copy"))
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .icon(&ic::COPY)
        .help(copy_help)
        .on_press(move |_s: &mut AppState, tx: &mut Tx| tx.copy(copy_text.clone()))
        .build(k)
        .key(copy_key);
    let mut title_row = row()
        .gap(6.0)
        .center_y()
        .child(text(title.to_string()).font(t.micro).color(t.text_faint))
        .child(
            text(count.to_string())
                .font(small_font(k))
                .color(t.text_faint),
        );
    if let Some(extra) = extra {
        title_row = title_row.child(rune::el().grow(1.0)).child(extra);
    } else {
        title_row = title_row.child(rune::el().grow(1.0));
    }
    title_row.child(copy_button)
}

pub fn view(s: &AppState, tab: &Tab, k: &'static Kit) -> El {
    let Some(state) = s.structure_tab(&tab.id) else {
        return loading_view(s, tab, k);
    };
    let t = Tokens::new(k);
    let table = tab.table.as_ref();
    let name = table
        .map(|table| format!("{}.{}", table.schema, table.name))
        .unwrap_or_else(|| tab.title.clone());
    let session_kind = s
        .conn
        .session(state.session_id)
        .map(|session| session.kind)
        .unwrap_or(db_core::DbKind::Postgres);
    let schema = state.schema.as_ref();
    let kind = schema.map(|schema| schema.table.kind).or_else(|| {
        table.and_then(|table| {
            s.explorer
                .tables
                .iter()
                .find(|entry| entry.schema == table.schema && entry.name == table.name)
                .map(|entry| entry.kind)
        })
    });

    let tab_id = tab.id.clone();
    let refresh = {
        let id = tab_id.clone();
        IconButton::new(&ic::REFRESH)
            .control_size(ControlSize::Regular)
            .variant(IconButtonVariant::Outline)
            .label(t!("grid.structure.refresh"))
            .help(t!("grid.structure.refresh"))
            .disabled(state.loading)
            .on_press(move |s: &mut AppState| s.structure_refresh(&id))
            .build(k)
            .key("structure-refresh")
    };
    let open_data = {
        let table = table.cloned();
        let estimated = schema.and_then(|schema| schema.table.estimated_rows);
        Button::new(t!("grid.structure.open_data"))
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Regular)
            .icon(&TABLE)
            .help(t!("grid.structure.open_data_help"))
            .disabled(table.is_none())
            .on_press(move |s: &mut AppState| {
                if let Some(table) = &table {
                    s.open_table(TabKind::Data, table.clone(), estimated);
                }
            })
            .build(k)
            .key("structure-open-data")
    };

    let mut header = row()
        .key("structure-toolbar")
        .w_full()
        .h(44.0)
        .shrink()
        .gap(10.0)
        .center_y()
        .px(12.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
        .child(
            rune::icon(&ic::CODE_LINES, 16.0)
                .color(t.icon_muted)
                .a11y_hidden(),
        )
        .child(
            Badge::new(t!("grid.structure.badge"))
                .variant(BadgeVariant::Neutral)
                .build(k),
        )
        .child(
            text(name.clone())
                .key("structure-table-name")
                .font(TextStyle {
                    size: k.text_size(13.0),
                    line_height: k.text_size(18.0),
                    ..k.ty.mono
                })
                .color(t.text)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if let Some(kind) = kind {
        header = header.child(
            Badge::new(table_kind_label(kind))
                .colors(
                    rune::Color::TRANSPARENT,
                    t.accent,
                    Some(k.alpha(t.accent, 0.55)),
                )
                .build(k)
                .key("structure-kind-badge"),
        );
    }
    if let Some(info) = schema.map(|schema| &schema.table) {
        if let Some(rows) = info.estimated_rows {
            header = header.child(
                text(tf!("grid.row_estimate", rows = format_compact(Some(rows))))
                    .font(small_font(k))
                    .color(t.text_faint)
                    .shrink()
                    .help(crate::ui::row_estimate_help(session_kind)),
            );
        }
        if let Some(comment) = info.comment.as_deref().filter(|c| !c.is_empty()) {
            header = header.child(
                text(comment.to_string())
                    .font(k.ty.ui_compact)
                    .color(t.text_muted)
                    .truncate()
                    .shrink()
                    .min_w(0.0)
                    .grow(1.0)
                    .help(comment),
            );
        } else {
            header = header.child(rune::el().grow(1.0));
        }
    } else {
        header = header.child(rune::el().grow(1.0));
    }
    if state.loading {
        header = header.child(
            Spinner::new()
                .size(14.0)
                .color(t.icon_muted)
                .build(k)
                .key("structure-loading"),
        );
    }
    header = header.child(open_data).child(refresh);

    let mut scroll = col()
        .key("structure-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .padding(14.0)
        .gap(18.0);

    if let Some(error) = &state.error {
        scroll = scroll.child(
            col()
                .w_full()
                .gap(8.0)
                .child(error_details(k, error, "structure-error"))
                .child(
                    Button::new(t!("common.action.retry"))
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .disabled(state.loading)
                        .on_press(move |s: &mut AppState| s.structure_refresh(&tab_id))
                        .build(k)
                        .key("structure-retry"),
                ),
        );
    }

    if state.loading && schema.is_none() {
        scroll = scroll.child(
            row()
                .key("structure-loading-row")
                .gap(8.0)
                .center_y()
                .child(Spinner::new().size(14.0).color(t.icon_muted).build(k))
                .child(
                    text(t!("grid.structure.loading").to_string())
                        .font(k.ty.body)
                        .color(t.text_muted),
                ),
        );
    }

    if let Some(schema) = schema {
        if let Some(comment) = schema.table.comment.as_deref().filter(|c| !c.is_empty()) {
            scroll = scroll.child(
                text(comment.to_string())
                    .key("structure-comment")
                    .font(k.ty.body)
                    .color(t.text_muted)
                    .wrap()
                    .max_w(720.0),
            );
        }

        // Columns -----------------------------------------------------------
        let columns_cols = [
            ColDef {
                title: "#",
                width: Width::Fixed(38.0),
                align: Align::End,
            },
            def(t!("grid.structure.header.name"), Width::Fixed(190.0)),
            def(t!("grid.structure.header.type"), Width::Fixed(170.0)),
            def(t!("grid.structure.header.null"), Width::Fixed(52.0)),
            def(t!("grid.structure.header.default"), Width::Flex(1.0)),
            def(t!("grid.structure.header.flags"), Width::Fixed(132.0)),
            def(t!("grid.structure.header.comment"), Width::Flex(1.4)),
        ];
        let column_rows: Vec<Vec<BodyCell>> = schema
            .columns
            .iter()
            .map(|column| column_row(s, column, k))
            .collect();
        let pk_note = if schema.primary_key.is_empty() {
            Some(
                text(t!("grid.structure.no_primary_key").to_string())
                    .font(small_font(k))
                    .color(t.text_faint),
            )
        } else {
            Some(
                text(tf!(
                    "grid.structure.primary_key",
                    columns = schema.primary_key.join(", ")
                ))
                .font(small_font(k))
                .color(t.text_muted),
            )
        };
        scroll = scroll.child(
            col()
                .key("structure-columns")
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(section_header(
                    t!("grid.structure.columns"),
                    t!("grid.structure.copy_columns_help"),
                    schema.columns.len(),
                    pk_note,
                    "structure-copy-columns",
                    columns_copy_text(schema),
                    k,
                ))
                .child(render_table(
                    "structure-columns-table",
                    &columns_cols,
                    column_rows,
                    k,
                )),
        );

        // Indexes -----------------------------------------------------------
        let index_cols = [
            def(t!("grid.structure.header.name"), Width::Fixed(200.0)),
            def(t!("grid.structure.header.columns"), Width::Fixed(180.0)),
            def(t!("grid.structure.header.flags"), Width::Fixed(140.0)),
            def(t!("grid.structure.header.method"), Width::Fixed(70.0)),
            def(t!("grid.structure.header.definition"), Width::Flex(2.0)),
        ];
        let index_rows: Vec<Vec<BodyCell>> = schema
            .indexes
            .iter()
            .map(|index| index_row(index, k))
            .collect();
        let index_body = if schema.indexes.is_empty() {
            text(t!("grid.structure.no_indexes").to_string())
                .key("structure-indexes-empty")
                .font(k.ty.body)
                .color(t.text_muted)
        } else {
            render_table("structure-indexes-table", &index_cols, index_rows, k)
        };
        scroll = scroll.child(
            col()
                .key("structure-indexes")
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(section_header(
                    t!("grid.structure.indexes"),
                    t!("grid.structure.copy_indexes_help"),
                    schema.indexes.len(),
                    None,
                    "structure-copy-indexes",
                    indexes_copy_text(schema),
                    k,
                ))
                .child(index_body),
        );

        // Foreign keys ------------------------------------------------------
        let fk_cols = [
            def(t!("grid.structure.header.name"), Width::Fixed(200.0)),
            def(t!("grid.structure.header.columns"), Width::Fixed(120.0)),
            def(t!("grid.structure.header.references"), Width::Flex(2.0)),
            def(t!("grid.structure.header.on_update"), Width::Fixed(100.0)),
            def(t!("grid.structure.header.on_delete"), Width::Fixed(100.0)),
        ];
        let fk_rows: Vec<Vec<BodyCell>> =
            schema.foreign_keys.iter().map(|fk| fk_row(fk, k)).collect();
        let fk_body = if schema.foreign_keys.is_empty() {
            text(t!("grid.structure.no_foreign_keys").to_string())
                .key("structure-foreign-keys-empty")
                .font(k.ty.body)
                .color(t.text_muted)
        } else {
            render_table("structure-foreign-keys-table", &fk_cols, fk_rows, k)
        };
        scroll = scroll.child(
            col()
                .key("structure-foreign-keys")
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(section_header(
                    t!("grid.structure.foreign_keys"),
                    t!("grid.structure.copy_foreign_keys_help"),
                    schema.foreign_keys.len(),
                    None,
                    "structure-copy-foreign-keys",
                    foreign_keys_copy_text(schema),
                    k,
                ))
                .child(fk_body),
        );
    }

    col()
        .key("structure-tab")
        .w_full()
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(k.c.bg_base)
        .child(header)
        .child(scroll)
}

fn loading_view(s: &AppState, tab: &Tab, k: &'static Kit) -> El {
    let _ = (s, tab);
    let t = Tokens::new(k);
    col()
        .key("structure-tab")
        .w_full()
        .h_full()
        .min_h(0.0)
        .center()
        .gap(8.0)
        .fill(k.c.bg_base)
        .child(Spinner::new().size(16.0).color(t.icon_muted).build(k))
        .child(
            text(t!("grid.structure.loading").to_string())
                .font(k.ty.body)
                .color(t.text_muted),
        )
}

fn column_row(s: &AppState, column: &ColumnInfo, k: &'static Kit) -> Vec<BodyCell> {
    let t = Tokens::new(k);
    let mut flags = row().gap(4.0).center_y().min_w(0.0).shrink();
    let mut has_flag = false;
    if column.is_primary_key {
        has_flag = true;
        flags = flags.child(
            rune::icon(&KEY_ROUND, 12.0)
                .color(t.accent)
                .help(t!("grid.structure.primary_key_help"))
                .a11y_hidden(),
        );
    }
    if let Some(identity) = &column.identity {
        has_flag = true;
        flags = flags.child(
            Badge::new("IDENTITY")
                .variant(BadgeVariant::Subtle)
                .build(k)
                .help(tf!("grid.structure.identity_help", identity = identity)),
        );
    }
    if let Some(generated) = &column.generated {
        has_flag = true;
        flags = flags.child(
            Badge::new("GENERATED")
                .variant(BadgeVariant::Subtle)
                .build(k)
                .help(tf!("grid.structure.generated_help", expression = generated)),
        );
    }
    if !has_flag {
        flags = flags.child(
            text("—".to_string())
                .font(small_font(k))
                .color(t.text_faint),
        );
    }
    let _ = s;
    vec![
        BodyCell::faint(column.ordinal.to_string()),
        BodyCell::text(column.name.clone()),
        BodyCell::muted(column.data_type.clone()),
        BodyCell::muted(if column.nullable { "✓" } else { "—" }).with_help(
            if column.nullable {
                t!("grid.structure.nullable")
            } else {
                "NOT NULL"
            }
            .to_string(),
        ),
        match &column.default {
            Some(default) => BodyCell::faint(default.clone()).with_help(default.clone()),
            None => BodyCell::faint("—"),
        },
        BodyCell::El(flags),
        match &column.comment {
            Some(comment) => BodyCell::muted(comment.clone())
                .wrap()
                .with_help(comment.clone()),
            None => BodyCell::faint("—"),
        },
    ]
}

fn index_row(index: &IndexInfo, k: &'static Kit) -> Vec<BodyCell> {
    let t = Tokens::new(k);
    let mut flags = row().gap(4.0).center_y().min_w(0.0).shrink();
    if index.is_primary {
        flags = flags.child(Badge::new("PRIMARY").variant(BadgeVariant::Accent).build(k));
    }
    if index.is_unique {
        flags = flags.child(
            Badge::new("UNIQUE")
                .colors(
                    rune::Color::TRANSPARENT,
                    t.accent,
                    Some(k.alpha(t.accent, 0.55)),
                )
                .build(k),
        );
    }
    if !index.is_primary && !index.is_unique {
        flags = flags.child(
            text("—".to_string())
                .font(small_font(k))
                .color(t.text_faint),
        );
    }
    vec![
        BodyCell::text(index.name.clone()),
        BodyCell::muted(index.columns.join(", ")),
        BodyCell::El(flags),
        BodyCell::faint(index.method.clone()),
        BodyCell::muted(index.definition.clone()).wrap(),
    ]
}

fn fk_row(fk: &ForeignKeyInfo, k: &'static Kit) -> Vec<BodyCell> {
    let t = Tokens::new(k);
    let referenced = TableRef {
        schema: fk.referenced_schema.clone(),
        name: fk.referenced_table.clone(),
    };
    let label = format!("{}.{}", fk.referenced_schema, fk.referenced_table);
    let help = tf!("grid.structure.open_structure_help", table = label);
    let link = Link::new(label)
        .variant(LinkVariant::Accent)
        .underline(LinkUnderline::Always)
        .font(body_font(k))
        .help(help)
        .on_press(move |s: &mut AppState| {
            let estimated = s
                .explorer
                .table_by_key(&crate::explorer::table_key(
                    &referenced.schema,
                    &referenced.name,
                ))
                .and_then(|table| table.estimated_rows);
            s.open_table_structure(referenced.clone(), estimated);
        });
    let reference_cell = row()
        .gap(4.0)
        .items_start()
        .min_w(0.0)
        .shrink()
        .child(
            text("→".to_string())
                .font(small_font(k))
                .color(t.text_faint)
                .shrink(),
        )
        .child(link.build(k))
        .child(
            text(format!(" ({})", fk.referenced_columns.join(", ")))
                .font(small_font(k))
                .color(t.text_muted)
                .wrap()
                .min_w(0.0)
                .shrink(),
        );
    vec![
        BodyCell::text(fk.name.clone()),
        BodyCell::muted(fk.columns.join(", ")),
        BodyCell::El(reference_cell),
        BodyCell::faint(fk.on_update.clone()),
        BodyCell::faint(fk.on_delete.clone()),
    ]
}

fn columns_copy_text(schema: &TableSchema) -> String {
    let mut out = [
        "#",
        t!("grid.structure.header.name"),
        t!("grid.structure.header.type"),
        t!("grid.structure.header.null"),
        t!("grid.structure.header.default"),
        t!("grid.structure.header.flags"),
        t!("grid.structure.header.comment"),
    ]
    .join("\t");
    for column in &schema.columns {
        let mut flags = Vec::new();
        if column.is_primary_key {
            flags.push("PRIMARY KEY".to_string());
        }
        if let Some(identity) = &column.identity {
            flags.push(format!("IDENTITY ({identity})"));
        }
        if let Some(generated) = &column.generated {
            flags.push(format!("GENERATED ({generated})"));
        }
        out.push('\n');
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            column.ordinal,
            column.name,
            column.data_type,
            if column.nullable {
                t!("grid.structure.yes")
            } else {
                t!("grid.structure.no")
            },
            column.default.as_deref().unwrap_or(""),
            flags.join(", "),
            column.comment.as_deref().unwrap_or(""),
        ));
    }
    out
}

fn indexes_copy_text(schema: &TableSchema) -> String {
    let mut out = [
        t!("grid.structure.header.name"),
        t!("grid.structure.header.columns"),
        t!("grid.structure.header.flags"),
        t!("grid.structure.header.method"),
        t!("grid.structure.header.definition"),
    ]
    .join("\t");
    for index in &schema.indexes {
        let mut flags = Vec::new();
        if index.is_primary {
            flags.push("PRIMARY".to_string());
        }
        if index.is_unique {
            flags.push("UNIQUE".to_string());
        }
        out.push('\n');
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}",
            index.name,
            index.columns.join(", "),
            flags.join(", "),
            index.method,
            index.definition,
        ));
    }
    out
}

fn foreign_keys_copy_text(schema: &TableSchema) -> String {
    let mut out = [
        t!("grid.structure.header.name"),
        t!("grid.structure.header.columns"),
        t!("grid.structure.header.references"),
        t!("grid.structure.header.on_update"),
        t!("grid.structure.header.on_delete"),
    ]
    .join("\t");
    for fk in &schema.foreign_keys {
        out.push('\n');
        out.push_str(&format!(
            "{}\t{}\t{}.{} ({})\t{}\t{}",
            fk.name,
            fk.columns.join(", "),
            fk.referenced_schema,
            fk.referenced_table,
            fk.referenced_columns.join(", "),
            fk.on_update,
            fk.on_delete,
        ));
    }
    out
}
