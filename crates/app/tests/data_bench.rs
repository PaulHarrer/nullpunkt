//! Headless scrolling benchmark for the Data tab: 100,000 rows × 30 columns.
//!
//! Run in release with:
//! `cargo test --release -p nullpunkt --test data_bench -- --ignored --nocapture`

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use nullpunkt_app::state::AppState;
use rune::{Cx, El, Env, Runtime};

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

#[test]
#[ignore = "benchmark"]
fn data_tab_scroll_100k_x_30() {
    let state = nullpunkt_app::test_support::bench_data_state(100_000, 30);
    VIEW_BUILDS.store(0, Ordering::Relaxed);
    let mut rt = Runtime::new(state, counted_view, SIZE, Env::new(true, 1.0));
    let first_start = Instant::now();
    rt.frame(0.0);
    let first_ms = first_start.elapsed().as_secs_f64() * 1e3;
    for _ in 0..12 {
        rt.frame(DT);
    }

    let elements = rt.elements();
    let mounted_rows = elements
        .iter()
        .filter(|e| e.role == "row" && e.key.as_deref() != Some("header") && !e.exiting)
        .count();
    let mounted_cells = elements
        .iter()
        .filter(|e| e.role == "gridcell" && !e.exiting)
        .count();
    drop(elements);

    let views_before = VIEW_BUILDS.load(Ordering::Relaxed);
    let commits_before = rt.stats.commits;
    let mut frame_ms = Vec::with_capacity(600);
    let mut commit_ms = Vec::new();
    for frame in 1..=600 {
        rt.wheel(640.0, 420.0, -48.0);
        let commits = rt.stats.commits;
        let started = Instant::now();
        rt.frame(frame as f64 * DT);
        let elapsed = started.elapsed().as_secs_f64() * 1e3;
        frame_ms.push(elapsed);
        if rt.stats.commits > commits {
            commit_ms.push(elapsed);
        }
    }
    let view_runs = VIEW_BUILDS.load(Ordering::Relaxed) - views_before;
    let commits = rt.stats.commits - commits_before;
    assert_eq!(view_runs, 0, "scrolling must not rebuild the view");

    let p50 = percentile(&mut frame_ms.clone(), 0.5);
    let p95 = percentile(&mut frame_ms.clone(), 0.95);
    let commit_p50 = percentile(&mut commit_ms, 0.5);
    let commit_p95 = percentile(&mut commit_ms, 0.95);
    println!(
        "data grid 100k x 30: first frame {first_ms:.1} ms; mounted {mounted_rows} rows / {mounted_cells} cells; \
         scroll frames p50 {p50:.3} ms p95 {p95:.3} ms; commit frames {commits} p50 {commit_p50:.3} ms p95 {commit_p95:.3} ms; view runs {view_runs}"
    );
    if !cfg!(debug_assertions) {
        assert!(
            p95 < 8.0,
            "scroll frame p95 {p95:.3} ms exceeds the 8 ms budget"
        );
    }
}
