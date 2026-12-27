//! Welcome content shown when the active session has no open tab (or no session
//! is active). Port of `src/components/tabs/WelcomeTab.tsx`: app pitch, primary
//! actions, the keyboard shortcut reference and version/update status.

use rune::{El, TextStyle, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Keybind, Kit};
use rune_theme_opencode::icons as ic;

use crate::palette::mod_label;
use crate::state::{AppState, DialogId};
use crate::tokens::Tokens;
use crate::ui::logo;

const LOGO_SIZE: f32 = 64.0;
/// Shortest window that fits the welcome content including the logo.
const LOGO_MIN_WINDOW_HEIGHT: f32 = 800.0;

struct ShortcutRow {
    action: &'static str,
    keys: Vec<String>,
}

fn shortcut_rows() -> Vec<ShortcutRow> {
    let m = mod_label().to_string();
    vec![
        ShortcutRow {
            action: t!("shell.shortcuts.command_palette"),
            keys: vec![m.clone(), "K".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.new_sql_tab"),
            keys: vec![m.clone(), "T".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.close_tab"),
            keys: vec![m.clone(), "W".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.switch_tab"),
            keys: vec![
                t!("common.key.ctrl").into(),
                "Tab".into(),
                format!("{}+Tab", t!("common.key.shift")),
            ],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.connection_manager"),
            keys: vec![m.clone(), t!("common.key.shift").into(), "C".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.filter_tables"),
            keys: vec!["/".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.refresh"),
            keys: vec!["F5".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.run_sql"),
            keys: vec![m.clone(), t!("common.key.enter").into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.cancel_query"),
            keys: vec!["Esc".into()],
        },
        ShortcutRow {
            action: t!("shell.shortcuts.grid"),
            keys: vec![
                t!("shell.shortcuts.arrows_key").into(),
                t!("common.key.enter").into(),
                tf!("shell.shortcuts.copy_key", modifier = m),
            ],
        },
    ]
}

fn shortcut_table(k: &Kit) -> El {
    let t = Tokens::new(k);
    let rows = shortcut_rows();
    let count = rows.len();
    let mut table = col()
        .key("shortcut-table")
        .w_full()
        .max_w(440.0)
        .radius(t.radius_sm)
        .border(1.0, t.border);
    for (index, entry) in rows.into_iter().enumerate() {
        table = table.child(
            row()
                .h(32.0)
                .w_full()
                .px(10.0)
                .gap(16.0)
                .center_y()
                .justify_between()
                .child(
                    text(entry.action.to_string())
                        .font(k.ty.body)
                        .color(t.text_muted),
                )
                .child(
                    row()
                        .gap(4.0)
                        .center_y()
                        .child(Keybind::new(&entry.keys).build(k)),
                ),
        );
        if index + 1 < count {
            table = table.child(rune::el().w_full().h(1.0).fill(t.border).a11y_hidden());
        }
    }
    table
}

pub fn view(s: &AppState, k: &'static Kit, cx: &rune::Cx<AppState>) -> El {
    let scale = cx.env().scale;
    let window_height = cx.window_size().1;
    let t = Tokens::new(k);
    let has_session = s.conn.active_session.is_some();

    let mut heading = col().items_center().gap(4.0);
    if window_height >= LOGO_MIN_WINDOW_HEIGHT {
        heading = heading.child(logo::view(LOGO_SIZE, scale).key("welcome-logo").mb(8.0));
    }
    let heading = heading.child(
        text(t!("shell.welcome.tagline").to_string())
            .font(TextStyle {
                size: k.text_size(20.0),
                weight: 600.0,
                line_height: k.text_size(28.0),
                ..k.ty.body_medium
            })
            .color(t.text),
    );

    let para_font = k.ty.body;
    let intro = col()
        .items_center()
        .gap(4.0)
        .child(
            text(t!("shell.welcome.intro_browse").to_string())
                .font(para_font)
                .color(t.text_muted),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(
                    text(t!("shell.welcome.jump_before").to_string())
                        .font(para_font)
                        .color(t.text_muted),
                )
                .child(Keybind::new(&[mod_label(), "K"]).build(k))
                .child(
                    text(t!("shell.welcome.jump_after").to_string())
                        .font(para_font)
                        .color(t.text_muted),
                ),
        )
        .child(
            text(t!("shell.welcome.read_only_note").to_string())
                .font(para_font)
                .color(t.text_muted),
        );

    let actions: El = if has_session {
        row()
            .key("welcome-actions")
            .gap(8.0)
            .center_y()
            .child(
                Button::new(t!("shell.welcome.new_sql_tab"))
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .icon(&ic::NEW_SESSION)
                    .on_press(|s: &mut AppState| {
                        s.new_sql_tab_active();
                    })
                    .build(k)
                    .key("welcome-new-sql"),
            )
            .child(
                Button::new(t!("shell.welcome.connections"))
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Regular)
                    .icon(&ic::PLUS)
                    .on_press(|s: &mut AppState| {
                        s.open_manager_new();
                    })
                    .build(k)
                    .key("welcome-connections"),
            )
    } else {
        row().key("welcome-actions").child(
            Button::new(t!("common.action.connect"))
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .icon(&ic::SERVER)
                .on_press(|s: &mut AppState| {
                    s.open_dialog(DialogId::ConnectionManager);
                })
                .build(k)
                .key("welcome-connect"),
        )
    };

    let shortcuts = col()
        .items_center()
        .gap(6.0)
        .child(
            text(t!("shell.welcome.shortcuts_title").to_string())
                .font(t.micro)
                .color(t.text_faint),
        )
        .child(shortcut_table(k));

    let mut inner = col()
        .key("welcome-view")
        .max_w(720.0)
        .items_center()
        .gap(20.0)
        .child(heading)
        .child(intro)
        .child(actions)
        .child(shortcuts);

    if let Some(info) = &s.app_info {
        let status = if s.update_available() {
            t!("shell.welcome.update_available")
        } else {
            t!("shell.welcome.latest_version")
        };
        let status_color = if s.update_available() {
            t.accent
        } else {
            t.text_faint
        };
        inner = inner.child(
            row()
                .key("welcome-version")
                .gap(6.0)
                .center_y()
                .child(text(status.to_string()).font(k.ty.body).color(status_color))
                .child(text("·".to_string()).font(k.ty.body).color(t.text_faint))
                .child(
                    text(format!("v{}", info.version))
                        .font(TextStyle {
                            size: k.text_size(13.0),
                            line_height: k.text_size(20.0),
                            ..k.ty.mono
                        })
                        .color(t.text_faint),
                ),
        );
    }

    col()
        .key("welcome")
        .w_full()
        .h_full()
        .min_h(0.0)
        .center()
        .padding(24.0)
        .child(lightning(s, cx))
        .child(inner)
}

// One short discharge every seven seconds. Rune drops the wake automatically
// when the welcome view unmounts. No polling between pulses.
fn pulse(ms: i64) -> (f32, i64) {
    const LEVELS: [f32; 8] = [0.35, 0.85, 0.55, 0.43, 0.33, 0.24, 0.16, 0.09];
    let phase = ms.rem_euclid(7000);
    match LEVELS.get((phase / 50) as usize) {
        Some(&level) => (level, 50 - phase % 50),
        None => (0.0, 7000 - phase),
    }
}

fn lightning(s: &AppState, cx: &rune::Cx<AppState>) -> El {
    let mut levels = [0.22, 0.22];
    if cx.window_focused() && !cx.is_reduced_motion() && !s.dialogs.is_open() {
        let now = cx.unix_ms();
        let (boost, delay) = pulse(now);
        levels[now.div_euclid(7000).rem_euclid(2) as usize] += boost * 0.8;
        cx.wake_at_unix(now + delay);
    }
    rune::canvas_with(move |[w, h], _| {
        let mut shape = rune::Shape::new();
        // Keep the central instructions clear even with the sidebar expanded.
        let span = ((w - 510.0) * 0.5).clamp(0.0, 290.0);
        if span < 32.0 {
            return shape;
        }
        for (side, level) in levels.into_iter().enumerate() {
            let blue = rune::Color::srgb(0x167aff);
            let mut seed = 173 + side as u32 * 67;
            let mut jitter = || {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 16) as f32 / 65535.0 - 0.5
            };
            let points: Vec<_> = (0..=48)
                .map(|i| {
                    let t = i as f32 / 48.0;
                    let x = span * t;
                    let y =
                        h * 0.23 + span * (0.55 * t + 0.07 * (t * 12.0).sin() + jitter() * 0.06);
                    if side == 0 { [x, y] } else { [w - x, h - y] }
                })
                .collect();
            for i in [9, 19, 28, 36] {
                let [x, y] = points[i];
                let dir = if side == 0 { 1.0 } else { -1.0 };
                let dy = if i % 2 == 0 { -0.21 } else { 0.17 };
                let fork: Vec<_> = (0..=12)
                    .map(|j| {
                        let t = j as f32 / 12.0;
                        [
                            x + dir * span * t * 0.23,
                            y + span * t * (dy + jitter() * 0.06),
                        ]
                    })
                    .collect();
                shape = shape.stroke(fork, 0.9, blue.alpha(level * 0.8));
            }
            shape = shape
                .stroke(points.clone(), 10.0, blue.alpha(level * 0.07))
                .stroke(points.clone(), 3.5, blue.alpha(level * 0.32))
                .stroke(points, 1.2, rune::Color::srgb(0x79cfff).alpha(level));
        }
        shape
    })
    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
    .a11y_hidden()
}

#[test]
fn lightning_sleeps_between_pulses() {
    assert_eq!(pulse(400), (0.0, 6600));
    assert_eq!(pulse(6999), (0.0, 1));
    assert_eq!(pulse(7000), pulse(0));
    assert_eq!(pulse(7049).1, 1);
}
