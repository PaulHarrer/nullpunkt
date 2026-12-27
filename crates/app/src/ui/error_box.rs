//! Shared `ErrorDetails` box (port of `src/components/ui/ErrorDetails.tsx`).

use rune::{El, TextStyle, col, row, text};
use rune_kit::Kit;

use crate::manager::DisplayError;
use crate::tokens::Tokens;

pub(crate) fn error_details(k: &'static Kit, error: &DisplayError, key: &str) -> El {
    let t = Tokens::new(k);
    let c = &k.c;
    let mut col_el = col()
        .key(key)
        .role("alert")
        .w_full()
        .min_w(0.0)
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
                        .color(t.danger)
                        .shrink(),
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
            text(tf!("shell.error_box.code", code = code))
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
            text(tf!("shell.error_box.hint", hint = hint))
                .font(k.ty.ui_compact)
                .color(t.danger)
                .wrap(),
        );
    }
    col_el
}
