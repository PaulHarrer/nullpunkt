//! Async bridge between the Rune UI thread and `app_core` service futures.
//!
//! All service calls are `async fn`s over an `Arc<AppState>` and must run on Tokio.
//! Rune's UI thread must never block on I/O, so every call goes through this module:
//!
//! * [`run_latest`] places `f(input).await` on the shared multi-thread Tokio runtime
//!   inside a Rune [`Latest<T>`] worker (Rune's own off-thread task pool). The result is
//!   delivered back to the UI thread through the slot's waker: [`AppState`]'s `poll`
//!   function takes it with `Latest::take` and applies it on the UI thread. A newer
//!   request supersedes older replies, so stale answers are dropped automatically.
//! * [`run_latest_sync`] does the same for the few synchronous `app_core` helpers
//!   (profile listing), still on Rune's worker pool.
//! * [`spawn`] starts a detached background future (MCP endpoint startup, etc.).
//! * [`block_on`] is only for shutdown at window close.
//!
//! [`AppState`]: crate::state::AppState

use std::future::Future;
use std::sync::OnceLock;

use rune::Latest;

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn build_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("nullpunkt-io")
        .build()
        .expect("failed to build the Tokio runtime")
}

/// Shared multi-thread Tokio runtime for all `app_core` futures.
///
/// Initialized lazily on the first async call (which already happens off the UI
/// thread inside `on_ready`-triggered work), so showing the first frame costs no
/// runtime startup.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(build_runtime)
}

/// Spawn a detached future on the shared runtime (no result delivered to the UI).
pub fn spawn<F>(future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    runtime().spawn(future);
}

/// Run `f(input)` to completion on the shared runtime and deliver its result through
/// `latest` on the UI thread.
///
/// The closure itself runs on Rune's worker pool (not the UI thread) and blocks that
/// worker on Tokio until the future finishes. `poll` in [`crate::state`] takes the
/// answer via `Latest::take` and updates state; the slot's waker schedules that poll.
///
/// ```
/// # use std::sync::Arc;
/// # use nullpunkt_app::{bridge, state::AppState};
/// # fn demo(core: Arc<app_core::state::AppState>, state: &AppState) {
/// bridge::run_latest(&state.profiles_task, Arc::clone(&core), |core| async move {
///     tokio::time::sleep(std::time::Duration::from_millis(1)).await;
///     app_core::service::profiles_list(&core)
/// });
/// # }
/// ```
pub fn run_latest<T, K, Fut>(
    latest: &Latest<T>,
    input: K,
    f: impl FnOnce(K) -> Fut + Send + 'static,
) where
    T: Send + 'static,
    K: Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    latest.request(input, move |input| runtime().block_on(f(input)));
}

/// Run a synchronous `app_core` helper off the UI thread, delivering its result through
/// `latest` on the UI thread.
pub fn run_latest_sync<T, K>(latest: &Latest<T>, input: K, f: impl FnOnce(K) -> T + Send + 'static)
where
    T: Send + 'static,
    K: Send + 'static,
{
    latest.request(input, f);
}

/// Block the calling thread on `future`. Only used for graceful shutdown on window
/// close, where the UI is already going away.
pub fn block_on<F: Future>(future: F) -> F::Output {
    runtime().block_on(future)
}
