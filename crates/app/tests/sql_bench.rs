//! Headless typing benchmark for the SQL editor: 5,000-line SQL buffer.
//!
//! Run in release with:
//! `cargo test --release -p nullpunkt --test sql_bench -- --ignored --nocapture`

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use nullpunkt_app::state::AppState;
use rune::{Cx, El, Env, Key, KeyEvent, Runtime};

const DT: f64 = 1.0 / 60.0;
const SIZE: (f32, f32) = (1280.0, 820.0);

static VIEW_BUILDS: AtomicUsize = AtomicUsize::new(0);

fn counted_view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    VIEW_BUILDS.fetch_add(1, Ordering::Relaxed);
    nullpunkt_app::view(s, cx)
}

fn percentile(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    values[((values.len() - 1) as f64 * p).round() as usize]
}

fn big_sql(lines: usize) -> String {
    let mut sql = String::with_capacity(lines * 64);
    for index in 0..lines {
        sql.push_str(&format!(
            "SELECT id, customer, status, total FROM public.orders WHERE id = {index};\n"
        ));
    }
    sql
}

#[test]
#[ignore = "benchmark"]
fn sql_editor_typing_5000_lines() {
    let sql = big_sql(5_000);
    let mut state = nullpunkt_app::test_support::fixture();
    nullpunkt_app::test_support::seed_demo(&mut state);
    let tab_id = nullpunkt_app::test_support::open_demo_sql_tab(&mut state, &sql);
    // Put the caret on a blank line in the middle of the document.
    let mid = sql
        .char_indices()
        .filter(|(_, ch)| *ch == '\n')
        .nth(2_500)
        .map(|(index, _)| index + 1)
        .unwrap_or(sql.len() / 2);
    if let Some(st) = state.sql_tabs.get_mut(&tab_id) {
        st.edit.set_caret(mid);
    }
    VIEW_BUILDS.store(0, Ordering::Relaxed);
    let mut rt = Runtime::new(state, counted_view, SIZE, Env::new(true, 1.0));
    let first_start = Instant::now();
    rt.frame(0.0);
    let first_ms = first_start.elapsed().as_secs_f64() * 1e3;
    for _ in 0..8 {
        rt.frame(DT);
    }
    // Focus the editor (click inside it) and re-place the caret.
    rt.click(&format!("sql-editor-{tab_id}"));
    rt.frame(DT);
    rt.update(|s, _| {
        if let Some(st) = s.sql_tabs.get_mut(&tab_id) {
            st.edit.set_caret(mid);
        }
    });
    for _ in 0..4 {
        rt.frame(DT);
    }
    assert!(rt.state.sql_tab(&tab_id).is_some(), "SQL tab state exists");

    let text = "SELECT id, customer, total FROM public.orders\nWHERE status = 'paid'\nORDER BY total DESC\nLIMIT 50;\n";
    let mut frame_ms = Vec::with_capacity(text.len() * 2);
    let views_before = VIEW_BUILDS.load(Ordering::Relaxed);
    let commits_before = rt.stats.commits;
    for (step, ch) in text.chars().enumerate() {
        let started = Instant::now();
        rt.key(KeyEvent::from(Key::Text(ch.to_string())));
        rt.frame(step as f64 * DT);
        frame_ms.push(started.elapsed().as_secs_f64() * 1e3);
    }
    let view_runs = VIEW_BUILDS.load(Ordering::Relaxed) - views_before;
    let commits = rt.stats.commits - commits_before;

    // Also measure plain space keystrokes (no completion popup changes).
    let space_views_before = VIEW_BUILDS.load(Ordering::Relaxed);
    let space_commits_before = rt.stats.commits;
    let mut space_ms = Vec::new();
    for step in 0..40 {
        let started = Instant::now();
        rt.key(KeyEvent::from(Key::Text(" ".to_string())));
        rt.frame((text.chars().count() + step) as f64 * DT);
        space_ms.push(started.elapsed().as_secs_f64() * 1e3);
    }
    let space_view_runs = VIEW_BUILDS.load(Ordering::Relaxed) - space_views_before;
    let space_commits = rt.stats.commits - space_commits_before;

    let p50 = percentile(&mut frame_ms.clone(), 0.5);
    let p95 = percentile(&mut frame_ms.clone(), 0.95);
    let max = percentile(&mut frame_ms, 1.0);
    println!(
        "sql editor typing 5000 lines ({} keystrokes): first frame {first_ms:.1} ms; frame p50 {p50:.3} ms p95 {p95:.3} ms max {max:.3} ms; view runs {view_runs}; commits {commits}",
        text.chars().count()
    );
    println!(
        "sql editor spaces (40 keystrokes): frame p50 {:.3} ms p95 {:.3} ms; view runs {space_view_runs}; commits {space_commits}",
        percentile(&mut space_ms.clone(), 0.5),
        percentile(&mut space_ms, 0.95),
    );
    if !cfg!(debug_assertions) {
        assert!(
            p95 < 4.0,
            "typing frame p95 {p95:.3} ms exceeds the 4 ms budget"
        );
    }
}
