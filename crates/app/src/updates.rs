//! In-app self-update backend for Windows (`rune-update`).
//!
//! Release feed: GitHub Releases of [`GITHUB_OWNER`]/[`GITHUB_REPO`]
//! (`releases/latest/download/latest.json`, stable channel). The manifest is
//! verified with an Ed25519 public key compiled in from the
//! `NULLPUNKT_UPDATE_PUBKEY` environment variable (standard base64, 32 bytes).
//! When the variable is missing/empty/invalid or the build is not a signed
//! release install, the updater is disabled and performs no network I/O.
//!
//! Behaviour (OpenCode-style, automatic):
//! * starts in `App::on_ready` → `AppState::begin_startup`, never before frame 1;
//! * checks ~10 s after startup and then every hour, downloads and verifies the
//!   payload in the background (`UpdaterService` on Rune's task queue) and
//!   exposes [`UpdateStatus::Ready`] once a staged update is verified;
//! * staging prewarms the new executable by running it with `--version`, which
//!   prints [`version_banner`] and exits immediately (no window opens); the
//!   swap itself only happens after the user clicks Update;
//! * all service work happens off the UI thread; results arrive through the
//!   Rune waker / `AppHandle::update` and are applied in `poll`;
//! * "Restart to Update" (`AppState::restart_to_update`) asks quit consent with
//!   `QuitReason::Update`, hands off to `--apply-update`, and quits (the Windows
//!   out-of-process supervisor swaps the bundle and relaunches).
//!
//! Disabled conditions: non-Windows targets, debug builds (`cfg(debug_assertions)`),
//! headless/scene/test runs, missing/invalid `NULLPUNKT_UPDATE_PUBKEY`, MSIX /
//! package-managed installs (`WindowsPlatform::build` returns `None`) and
//! installs that are not owned by a Nullpunkt `win-setup` installation
//! (`install.json` receipt or Apps & features entry absent, e.g. running from
//! `target\release` or a portable `win-zip` folder).

use std::path::Path;

use rune::{AppHandle, Tx};

use crate::state::AppState;

/// GitHub repository that hosts Nullpunkt releases.
pub const GITHUB_OWNER: &str = "PaulHarrer";
/// GitHub repository that hosts Nullpunkt releases.
pub const GITHUB_REPO: &str = "nullpunkt";
/// Asset name of the signed `schema: 1` release manifest in each release.
pub const MANIFEST_ASSET: &str = "latest.json";
/// Release channel tracked by the updater.
pub const RELEASE_CHANNEL: &str = "stable";
/// Delay after startup before the first automatic update check.
pub const INITIAL_CHECK_DELAY: std::time::Duration = std::time::Duration::from_secs(10);
/// Interval between automatic background update checks.
pub const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Directory inside the app config dir holding the updater store and helper
/// staging/log files.
const UPDATES_DIR_NAME: &str = "updates";
/// File name of the persisted `rune-update` store inside [`UPDATES_DIR_NAME`].
const STORE_FILE_NAME: &str = "update-store.json";

/// Application name used by `UpdaterConfig` / Windows `ProductSpec`.
const APP_NAME: &str = "Nullpunkt";
/// Executable file name inside the Windows install root.
const EXE_NAME: &str = "nullpunkt.exe";
/// Filesystem/feed slug of the application.
const APP_SLUG: &str = "nullpunkt";
/// Publisher as configured in `crates/app/rune.toml`.
const PUBLISHER_CN: &str = "CN=Nullpunkt";

/// Compile-time Ed25519 public key (standard base64, 32 bytes) used to verify
/// `latest.json` signatures. Set `NULLPUNKT_UPDATE_PUBKEY` at build time; when
/// unset or empty the updater is disabled and performs no network I/O. Never
/// commit a secret signing seed anywhere in the repository.
const UPDATE_PUBKEY_B64: Option<&str> = option_env!("NULLPUNKT_UPDATE_PUBKEY");

/// UI-facing self-update state rendered by the titlebar / welcome view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    /// No update staged (updater disabled, idle, checking finished up-to-date).
    #[default]
    Idle,
    /// A background check is running.
    Checking,
    /// A verified release is being downloaded and staged.
    Downloading {
        /// Version being downloaded.
        version: String,
        /// Bytes downloaded so far (0 if not reported yet).
        downloaded: u64,
        /// Expected total payload bytes (0 if unknown).
        total: u64,
    },
    /// A verified update is staged on disk and ready to install on restart.
    Ready {
        /// Staged release version.
        version: String,
    },
    /// Installation/handoff was requested and the app is restarting into the update.
    Installing {
        /// Release version being installed.
        version: String,
    },
    /// The last check/stage/install failed.
    Error(String),
}

impl UpdateStatus {
    /// Staged update version when the status is [`UpdateStatus::Ready`].
    pub fn ready_version(&self) -> Option<&str> {
        match self {
            Self::Ready { version } => Some(version.as_str()),
            _ => None,
        }
    }
}

/// What the UI thread must do after polling the updater.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffAction {
    /// Quit now; the out-of-process `--apply-update` helper swaps the bundle and
    /// relaunches the replacement (Windows).
    Quit,
    /// Quit and relaunch the current executable (platforms where the updater
    /// relaunches in-process).
    Relaunch,
}

/// Result of [`Updater::poll`].
#[derive(Default)]
pub struct UpdaterPoll {
    /// The exposed [`UpdateStatus`] changed.
    pub changed: bool,
    /// The update handoff completed and the app should exit (or relaunch).
    pub handoff: Option<HandoffAction>,
}

/// The `--version` banner printed by this executable, matching what
/// `rune-update`'s `verify_version_banner` expects:
/// `<slug> <version> (<channel>)`. Available on all platforms.
pub fn version_banner() -> String {
    format!(
        "{APP_SLUG} {} ({RELEASE_CHANNEL})",
        env!("CARGO_PKG_VERSION")
    )
}

/// Returns the compiled-in Ed25519 public key, or `None` when the build did not
/// provision a valid `NULLPUNKT_UPDATE_PUBKEY`.
pub fn configured_public_key() -> Option<[u8; 32]> {
    UPDATE_PUBKEY_B64.and_then(decode_base64_32)
}

/// Decodes a standard-base64 string into exactly 32 bytes (Ed25519 public key).
fn decode_base64_32(input: &str) -> Option<[u8; 32]> {
    let bytes = input.trim().as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let total = chunks.len();
    for (index, chunk) in chunks.iter().enumerate() {
        let last = index + 1 == total;
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let symbols = 4 - pad;
        let mut vals = [0u8; 4];
        for (i, &b) in chunk.iter().take(symbols).enumerate() {
            vals[i] = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
        }
        if symbols >= 2 {
            out.push((vals[0] << 2) | (vals[1] >> 4));
        }
        if symbols >= 3 {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if symbols == 4 {
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    out.try_into().ok()
}

/// Owns the background `rune-update` service and its UI-facing status.
pub struct Updater {
    status: UpdateStatus,
    handle: Option<AppHandle<AppState>>,
    #[cfg(windows)]
    service: Option<rune_update::service::UpdaterService>,
    #[cfg(windows)]
    pending_installs: Vec<rune_update::service::Ticket>,
}

impl Default for Updater {
    fn default() -> Self {
        Self {
            status: UpdateStatus::Idle,
            handle: None,
            #[cfg(windows)]
            service: None,
            #[cfg(windows)]
            pending_installs: Vec::new(),
        }
    }
}

impl Updater {
    /// Attach the Rune app handle used by the background waker and the
    /// quit-consent requester. Called once from `App::on_ready`.
    pub fn attach(&mut self, handle: AppHandle<AppState>) {
        self.handle = Some(handle);
    }

    /// Current UI-facing update status.
    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    /// Whether the background updater service is running (false when disabled,
    /// e.g. debug/headless/portable/non-Windows builds).
    #[cfg(windows)]
    pub fn is_active(&self) -> bool {
        self.service.is_some()
    }

    /// Never active on non-Windows targets.
    #[cfg(not(windows))]
    pub fn is_active(&self) -> bool {
        false
    }

    /// Start the background updater service if this build and installation
    /// permit it. No-op when disabled (debug build, headless/scene/test run,
    /// non-Windows, missing public key) or already started.
    #[cfg(windows)]
    pub fn start(&mut self, config_dir: &Path) {
        use std::sync::{Arc, Mutex};

        use rune::{QuitReason, Waker};
        use rune_update::config::UpdaterConfig;
        use rune_update::feed::{Feed, GitHubReleasesFeed};
        use rune_update::hooks::UpdateHooks;
        use rune_update::model::BuildChannel;
        use rune_update::platform::Platform;
        use rune_update::service::{QuitDecision, QuitRequester, UpdaterService};
        use rune_update::store::{FileUpdateStore, UpdateStore};
        use rune_update::transport::{Transport, UreqTransport};
        use rune_update::trust::{SignatureMode, TrustPolicy};
        use rune_update::windows::{WindowsOptions, WindowsPlatform};

        if self.service.is_some() {
            return;
        }
        if cfg!(debug_assertions) || rune::is_headless() {
            return;
        }
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let Some(pubkey) = configured_public_key() else {
            if UPDATE_PUBKEY_B64.is_some() {
                tracing::warn!(
                    target: "nullpunkt::update",
                    "self-update disabled: NULLPUNKT_UPDATE_PUBKEY is not a valid base64 32-byte Ed25519 public key"
                );
            }
            return;
        };
        let Ok(exe) = std::env::current_exe() else {
            tracing::warn!(
                target: "nullpunkt::update",
                "self-update disabled: could not resolve the running executable"
            );
            return;
        };

        let version = env!("CARGO_PKG_VERSION");
        let updates_dir = config_dir.join(UPDATES_DIR_NAME);
        let store: Arc<dyn UpdateStore> =
            Arc::new(FileUpdateStore::new(updates_dir.join(STORE_FILE_NAME)));

        let mut config = UpdaterConfig::new(APP_NAME, version);
        config.app_slug = APP_SLUG.to_owned();
        config.bundle_id = app_core::APP_IDENTIFIER.to_owned();
        config.build_channel = BuildChannel::Stable;
        config.feed_channel = RELEASE_CHANNEL.to_owned();
        config.auto_check = true;
        config.auto_install_on_ready = false;
        config.install_on_quit = false;
        config.initial_delay = INITIAL_CHECK_DELAY;
        config.check_interval = CHECK_INTERVAL;
        config.updates_dir = Some(updates_dir.clone());
        config.trust = TrustPolicy {
            ed25519_public_keys: vec![pubkey],
            signature_mode: SignatureMode::Required,
            enforce_monotonic_sequence: true,
            ..TrustPolicy::default()
        };

        let feed: Arc<dyn Feed> = Arc::new(
            GitHubReleasesFeed::latest_download(GITHUB_OWNER, GITHUB_REPO)
                .with_asset_name(MANIFEST_ASSET),
        );
        let transport: Arc<dyn Transport> = Arc::new(UreqTransport::new());
        let product = product_spec(version);
        let hooks: Arc<dyn UpdateHooks> = Arc::new(AppHooks);
        let hooks_for_platform = hooks.clone();
        let config_for_platform = config.clone();
        let store_for_platform = store.clone();

        let make: rune_update::service::MakePlatform = Box::new(move || {
            if !is_owned_install(&exe, &product) {
                tracing::info!(
                    target: "nullpunkt::update",
                    "self-update disabled: running outside an owned Nullpunkt installation"
                );
                return None;
            }
            let platform = WindowsPlatform::build(
                &exe,
                config_for_platform,
                feed,
                transport,
                Some(store_for_platform),
                Some(hooks_for_platform),
                WindowsOptions {
                    product: Some(product),
                    ..WindowsOptions::default()
                },
            )?;
            Some(platform as Arc<dyn Platform>)
        });

        let quit_handle = handle.clone();
        let quit_requester: QuitRequester = Arc::new(move |_attempt, reply| {
            let reply_slot = Arc::new(Mutex::new(Some(reply)));
            let wake_after = quit_handle.clone();
            quit_handle.request_quit_then(QuitReason::Update, move |approved| {
                let decision = if approved {
                    QuitDecision::Approved
                } else {
                    QuitDecision::Cancelled
                };
                if let Some(cb) = reply_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    cb(decision);
                }
                wake_after.update(|s: &mut AppState, tx: &mut Tx| {
                    s.poll_updater(tx);
                });
            });
        });

        let wake_handle = handle.clone();
        let waker: Waker = Arc::new(move || {
            wake_handle.update(|s: &mut AppState, tx: &mut Tx| {
                s.poll_updater(tx);
            });
        });

        self.service = Some(UpdaterService::start(
            &config,
            make,
            Some(store),
            Some(hooks),
            Some(quit_requester),
            Some(waker),
        ));
        tracing::info!(
            target: "nullpunkt::update",
            version,
            update_dir = %updates_dir.display(),
            "self-update service started"
        );
    }

    /// Disabled on non-Windows targets.
    #[cfg(not(windows))]
    pub fn start(&mut self, _config_dir: &Path) {}

    /// Ask the service to install the staged update (`UpdaterService::install`),
    /// which emits the quit-consent handoff through [`QuitRequester`].
    #[cfg(windows)]
    pub fn request_install(&mut self) {
        let UpdateStatus::Ready { version } = self.status.clone() else {
            return;
        };
        if self.service.is_none() {
            return;
        }
        self.status = UpdateStatus::Installing { version };
        let Some(service) = self.service.as_mut() else {
            return;
        };
        let ticket = service.install();
        self.pending_installs.push(ticket);
    }

    /// No-op when the updater is unavailable.
    #[cfg(not(windows))]
    pub fn request_install(&mut self) {}

    /// Poll the service, settle install tickets and map its snapshot to
    /// [`UpdateStatus`]. Never blocks: all work runs on the updater's own queue.
    #[cfg(windows)]
    pub fn poll(&mut self, tx: &mut Tx) -> UpdaterPoll {
        use rune_update::service::Answer;

        let mut out = UpdaterPoll::default();
        let Some(service) = self.service.as_mut() else {
            return out;
        };

        let _ = service.poll();

        let mut status_override: Option<UpdateStatus> = None;
        let mut still_installing = Vec::with_capacity(self.pending_installs.len());
        for ticket in self.pending_installs.drain(..) {
            match service.take_answer(ticket) {
                Some(Answer::Installed(Ok(()))) => {}
                Some(Answer::Installed(Err(why))) => {
                    tx.cancel_quit();
                    if why != "Update cancelled" {
                        status_override = Some(UpdateStatus::Error(why));
                    }
                }
                Some(Answer::Checked(_)) => {}
                None => still_installing.push(ticket),
            }
        }
        self.pending_installs = still_installing;

        if let Some(err) = service.take_apply_error() {
            tx.cancel_quit();
            status_override = Some(UpdateStatus::Error(err));
        }

        let relaunch = service.relaunches();
        if service.take_handoff_quit() {
            out.handoff = Some(if relaunch {
                HandoffAction::Relaunch
            } else {
                HandoffAction::Quit
            });
        }

        let snapshot = service.snapshot();
        let mapped =
            status_override.unwrap_or_else(|| status_from_view(&snapshot.state, snapshot.progress));

        if mapped != self.status {
            if matches!(mapped, UpdateStatus::Error(_))
                && !matches!(self.status, UpdateStatus::Error(_))
            {
                tx.cancel_quit();
            }
            self.status = mapped;
            out.changed = true;
        }
        out
    }

    /// No-op when the updater is unavailable.
    #[cfg(not(windows))]
    pub fn poll(&mut self, _tx: &mut Tx) -> UpdaterPoll {
        UpdaterPoll::default()
    }

    /// Called on window close / app quit: forget pending tickets and let the
    /// service dispose itself (`UpdaterService::quitting`).
    pub fn on_quit(&mut self) {
        #[cfg(windows)]
        if let Some(service) = self.service.as_mut() {
            for ticket in self.pending_installs.drain(..) {
                service.forget(ticket);
            }
            let _ = service.quitting();
        }
    }
}

/// Handles the Windows installer/uninstaller invocations early in `main`:
/// `--install-windows`, `--uninstall`, `--uninstall-cleanup`, and a
/// double-clicked `win-setup` executable carrying an `RNWINSETUP_V1` overlay.
/// Returns immediately on normal launches. Keeping this call (and therefore
/// `win_install::cli::WIN_INSTALL_MARKER`) in the binary is required for
/// `rune bundle --format win-setup` to accept the executable and for an
/// installed app to write `install.json` / its Apps & features entry (which
/// the updater's ownership pre-check relies on).
#[cfg(windows)]
pub fn run_installer_if_asked() {
    rune_update::win_install::cli::run_if_asked_with_product(
        || Some(product_spec(env!("CARGO_PKG_VERSION"))),
        app_core::config_dir,
    );
}

/// Runs the Windows `--apply-update` supervisor when the process was started as
/// the update helper. Must be called at the very top of `main`, before `--mcp`
/// handling and before Rune/logging initialize.
#[cfg(windows)]
pub fn run_supervisor_if_asked() {
    use std::sync::Arc;

    use rune_update::store::{FileUpdateStore, UpdateStore};
    use rune_update::windows::supervisor::SupervisorConfig;

    rune_update::windows::run_if_asked_with(|| {
        let config_dir = app_core::config_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let updates_dir = config_dir.join(UPDATES_DIR_NAME);
        let store: Arc<dyn UpdateStore> =
            Arc::new(FileUpdateStore::new(updates_dir.join(STORE_FILE_NAME)));
        SupervisorConfig {
            product: Some(product_spec(env!("CARGO_PKG_VERSION"))),
            store: Some(store),
            ..SupervisorConfig::default()
        }
    });
}

/// Builds the Windows product identity shared by the `win-setup` installer
/// receipt checks, the updater platform and the `--apply-update` supervisor.
#[cfg(windows)]
fn product_spec(version: &str) -> rune_update::win_install::ProductSpec {
    rune_update::win_install::ProductSpec::new(
        APP_NAME,
        app_core::APP_IDENTIFIER,
        EXE_NAME,
        version,
    )
    .with_shortcut_basename(APP_NAME)
    .with_folder(APP_NAME)
    .with_scheme(APP_SLUG)
    .with_publisher(PUBLISHER_CN)
    .with_app_artifact(APP_SLUG, APP_SLUG)
    .with_channels(RELEASE_CHANNEL, RELEASE_CHANNEL)
}

/// Whether `exe` lives inside an owned Nullpunkt installation: an
/// `install.json` receipt matching the product spec, or an Apps & features
/// (`HKCU\...\Uninstall\<app_id>`) entry pointing at the install root (written
/// by Rune's `win-setup` installer). Portable `win-zip`/`win-dir` folders and
/// `target\release` runs are not owned, so the updater stays disabled there.
///
/// Note: with `WindowsPublisherPolicy::Disabled` (no Authenticode certificate
/// yet) `rune-update`'s internal `resolve_owned` unconditionally returns
/// `true`, so this pre-check is what keeps non-installed builds disabled.
#[cfg(windows)]
fn is_owned_install(exe: &Path, product: &rune_update::win_install::ProductSpec) -> bool {
    let Some(root) = exe.parent() else {
        return false;
    };
    rune_update::win_install::has_receipt(product, root)
        || rune_update::win_install::installed_by_setup(product, root)
}

/// Maps the service snapshot view to the UI status.
#[cfg(windows)]
fn status_from_view(
    view: &rune_update::machine::View,
    progress: Option<rune_update::service::Progress>,
) -> UpdateStatus {
    use rune_update::machine::View;

    match view {
        View::Checking => UpdateStatus::Checking,
        View::Downloading(version) => UpdateStatus::Downloading {
            version: version.clone(),
            downloaded: progress.map_or(0, |p| p.downloaded),
            total: progress.map_or(0, |p| p.total),
        },
        View::Ready(version) => UpdateStatus::Ready {
            version: version.clone(),
        },
        View::Installing(version) => UpdateStatus::Installing {
            version: version.clone(),
        },
        View::DownloadRequired(version) => {
            UpdateStatus::Error(tf!("errors.update.manual_download", version = version))
        }
        View::Error(message) => UpdateStatus::Error(message.clone()),
        View::Starting | View::Disabled | View::Idle | View::UpToDate | View::Installed(_) => {
            UpdateStatus::Idle
        }
    }
}

/// Routes updater diagnostics through `tracing` instead of stderr.
#[cfg(windows)]
struct AppHooks;

#[cfg(windows)]
impl rune_update::hooks::UpdateHooks for AppHooks {
    fn on_log(&self, is_error: bool, msg: &str) {
        if is_error {
            tracing::warn!(target: "nullpunkt::update", "{msg}");
        } else {
            tracing::info!(target: "nullpunkt::update", "{msg}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decoder_accepts_32_byte_keys_and_rejects_bad_input() {
        // Standard base64 of the 32 bytes 1..=32.
        let encoded = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
        let mut expected = [0u8; 32];
        for (i, slot) in expected.iter_mut().enumerate() {
            *slot = i as u8 + 1;
        }
        assert_eq!(decode_base64_32(encoded), Some(expected));
        assert_eq!(decode_base64_32(""), None);
        assert_eq!(decode_base64_32("not base64"), None);
        assert_eq!(decode_base64_32("AAAA"), None);
        // 16 bytes (24 base64 characters) must not be accepted.
        assert_eq!(decode_base64_32("AAAAAAAAAAAAAAAAAAAAAA=="), None);
    }

    #[test]
    fn update_status_ready_version_only_for_ready() {
        assert_eq!(UpdateStatus::Idle.ready_version(), None);
        assert_eq!(
            UpdateStatus::Ready {
                version: "1.2.3".into()
            }
            .ready_version(),
            Some("1.2.3")
        );
        assert_eq!(
            UpdateStatus::Installing {
                version: "1.2.3".into()
            }
            .ready_version(),
            None
        );
    }
}
