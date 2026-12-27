//! Connection manager model and actions (port of
//! `src/components/connection/ConnectionManager.tsx`, `ProfileForm.tsx`,
//! `src/stores/connectionStore.ts`, `src/lib/dbKind.ts` and `src/lib/errors.ts`).
//!
//! Pure form validation, serialization and secret-update semantics live in
//! [`ProfileDraft`] so they are unit-testable without a window. The async
//! actions spawn `app_core::service` futures off the UI thread through
//! [`crate::bridge::run_latest`] and apply their results in
//! [`AppState::poll_manager`].

use crate::i18n::localize_error;
use std::path::PathBuf;
use std::sync::Arc;

use app_core::dto::{AppInfo, DbKindInfo, PasswordUpdate};
use app_core::error::CommandError;
use app_core::service;
use db_core::{
    ConnectionProfile, DEFAULT_CONNECT_TIMEOUT_MS, DEFAULT_STATEMENT_TIMEOUT_MS, DbKind,
    SshAuthMethod, SshTunnelConfig, SslConfig, SslMode, TabColor,
};
use rune::{TextEdit, Tx};
use rune_kit::SelectState;
use uuid::Uuid;

use crate::bridge;
use crate::state::{AppState, DialogId};

/// Nil UUID: the backend assigns a fresh UUID when saving a new profile.
pub const NIL_ID: Uuid = Uuid::nil();
/// Default SSH port for a new tunnel.
pub const DEFAULT_SSH_PORT: u16 = 22;
/// UI cap for the live-session statement timeout (24 hours).
pub const MAX_SESSION_TIMEOUT_MS: u64 = 86_400_000;
/// Maximum length (in characters) of a connection's tab label.
pub const MAX_TAB_LABEL_CHARS: usize = 12;

const FALLBACK_KINDS: [(DbKind, bool, Option<u16>); 4] = [
    (DbKind::Postgres, true, Some(5432)),
    (DbKind::MySql, true, Some(3306)),
    (DbKind::Sqlite, false, None),
    (DbKind::Mssql, false, Some(1433)),
];

const SSL_MODES: [SslMode; 5] = [
    SslMode::Disable,
    SslMode::Prefer,
    SslMode::Require,
    SslMode::VerifyCa,
    SslMode::VerifyFull,
];

/// Human label for a database kind (port of `DB_KIND_LABELS`).
pub fn db_kind_label(kind: DbKind) -> &'static str {
    kind.label()
}

/// Database kind options with availability and default port (port of
/// `appInfo?.availableKinds ?? FALLBACK_KINDS`).
pub fn kind_options(app_info: Option<&AppInfo>) -> Vec<DbKindInfo> {
    match app_info {
        Some(info) if !info.available_kinds.is_empty() => info.available_kinds.clone(),
        _ => FALLBACK_KINDS
            .iter()
            .map(|&(kind, available, default_port)| DbKindInfo {
                kind,
                badge: kind.badge().to_string(),
                available,
                default_port,
            })
            .collect(),
    }
}

/// Default username hint for a new connection of `kind`.
pub fn default_username(kind: DbKind) -> &'static str {
    match kind {
        DbKind::MySql => "root",
        _ => "postgres",
    }
}

/// Default TCP port from app info, falling back to the built-in port table.
pub fn kind_default_port(kind: DbKind, app_info: Option<&AppInfo>) -> Option<u16> {
    if let Some(entry) =
        app_info.and_then(|info| info.available_kinds.iter().find(|entry| entry.kind == kind))
    {
        return entry.default_port;
    }
    FALLBACK_KINDS
        .iter()
        .find(|&&(entry, _, _)| entry == kind)
        .and_then(|&(_, _, port)| port)
}

/// The five SSL modes in menu order.
pub fn ssl_modes() -> &'static [SslMode] {
    &SSL_MODES
}

/// Wire label for an SSL mode (`disable`, `verify-ca`, ...).
pub fn ssl_mode_label(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify-ca",
        SslMode::VerifyFull => "verify-full",
    }
}

/// Parse an SSL mode label back into [`SslMode`].
pub fn parse_ssl_mode(value: &str) -> Option<SslMode> {
    SSL_MODES
        .iter()
        .copied()
        .find(|&mode| ssl_mode_label(mode) == value)
}

/// Parse a non-negative integer the way `parseNonNegativeInt` does: trimmed
/// ASCII digits only, within JavaScript's safe-integer range.
pub fn parse_non_negative_int(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = trimmed.parse::<u64>().ok()?;
    (value <= 9_007_199_254_740_991).then_some(value)
}

/// Which SSH authentication method the form is set to. New tunnels start with a
/// private key; saved profiles keep their own method.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SshAuthKind {
    Password,
    #[default]
    PrivateKey,
}

impl SshAuthKind {
    pub fn from_method(method: &SshAuthMethod) -> Self {
        match method {
            SshAuthMethod::Password => SshAuthKind::Password,
            SshAuthMethod::PrivateKey { .. } => SshAuthKind::PrivateKey,
        }
    }
}

/// Form-level validation messages (port of `FormErrors`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormErrors {
    pub name: Option<String>,
    pub host: Option<String>,
    pub port: Option<String>,
    pub database: Option<String>,
    pub username: Option<String>,
    pub statement_timeout: Option<String>,
    pub connect_timeout: Option<String>,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<String>,
    pub ssh_username: Option<String>,
    pub ssh_key_path: Option<String>,
    pub tab_label: Option<String>,
}

impl FormErrors {
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.host.is_none()
            && self.port.is_none()
            && self.database.is_none()
            && self.username.is_none()
            && self.statement_timeout.is_none()
            && self.connect_timeout.is_none()
            && self.ssh_host.is_none()
            && self.ssh_port.is_none()
            && self.ssh_username.is_none()
            && self.ssh_key_path.is_none()
            && self.tab_label.is_none()
    }
}

/// Serialized form state used for dirty tracking (mirrors `initialValuesRef`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FieldValues {
    name: String,
    tab_label: String,
    tab_color: Option<TabColor>,
    kind: DbKind,
    host: String,
    port: String,
    database: String,
    username: String,
    password: String,
    ssl_mode: SslMode,
    root_cert_path: String,
    read_only: bool,
    statement_timeout: String,
    connect_timeout: String,
    ssh_enabled: bool,
    ssh_host: String,
    ssh_port: String,
    ssh_username: String,
    ssh_auth: SshAuthKind,
    ssh_key_path: String,
    ssh_secret: String,
}

/// The editable profile form (port of `ProfileForm.tsx` state + helpers).
#[derive(Clone, Debug)]
pub struct ProfileDraft {
    pub name: TextEdit,
    pub tab_label: TextEdit,
    pub tab_color: Option<TabColor>,
    pub kind: DbKind,
    pub host: TextEdit,
    pub port: TextEdit,
    pub database: TextEdit,
    pub username: TextEdit,
    pub password: TextEdit,
    pub password_cleared: bool,
    pub ssl_mode: SslMode,
    pub root_cert_path: TextEdit,
    pub read_only: bool,
    pub statement_timeout: TextEdit,
    pub connect_timeout: TextEdit,
    pub ssh_enabled: bool,
    pub ssh_host: TextEdit,
    pub ssh_port: TextEdit,
    pub ssh_username: TextEdit,
    pub ssh_auth: SshAuthKind,
    pub ssh_key_path: TextEdit,
    pub ssh_secret: TextEdit,
    pub ssh_secret_cleared: bool,
    saved: Option<ConnectionProfile>,
    initial: FieldValues,
}

impl ProfileDraft {
    /// Create a draft from a saved profile (`None` = new, unsaved profile).
    pub fn from_profile(profile: Option<&ConnectionProfile>, app_info: Option<&AppInfo>) -> Self {
        let draft = match profile {
            Some(profile) => Self::existing(profile),
            None => Self::new_draft(app_info),
        };
        let initial = draft.values();
        Self { initial, ..draft }
    }

    fn new_draft(app_info: Option<&AppInfo>) -> Self {
        let kind = DbKind::Postgres;
        let port = kind_default_port(kind, app_info)
            .map(|p| p.to_string())
            .unwrap_or_else(|| "5432".to_string());
        let mut draft = Self {
            name: TextEdit::default(),
            tab_label: TextEdit::default(),
            tab_color: None,
            kind,
            host: TextEdit::new("localhost"),
            port: TextEdit::new(port),
            database: TextEdit::default(),
            username: TextEdit::new(default_username(kind)),
            password: TextEdit::default(),
            password_cleared: false,
            ssl_mode: SslMode::Prefer,
            root_cert_path: TextEdit::default(),
            read_only: true,
            statement_timeout: TextEdit::new(DEFAULT_STATEMENT_TIMEOUT_MS.to_string()),
            connect_timeout: TextEdit::new(DEFAULT_CONNECT_TIMEOUT_MS.to_string()),
            ssh_enabled: false,
            ssh_host: TextEdit::default(),
            ssh_port: TextEdit::new(DEFAULT_SSH_PORT.to_string()),
            ssh_username: TextEdit::default(),
            ssh_auth: SshAuthKind::default(),
            ssh_key_path: TextEdit::default(),
            ssh_secret: TextEdit::default(),
            ssh_secret_cleared: false,
            saved: None,
            initial: empty_values(),
        };
        draft.initial = draft.values();
        draft
    }

    fn existing(profile: &ConnectionProfile) -> Self {
        let ssh = profile.ssh_tunnel.as_ref();
        let ssh_auth = ssh
            .map(|tunnel| SshAuthKind::from_method(&tunnel.auth))
            .unwrap_or_default();
        let ssh_key_path = match ssh.map(|tunnel| &tunnel.auth) {
            Some(SshAuthMethod::PrivateKey { key_path }) => key_path.clone(),
            _ => String::new(),
        };
        let mut draft = Self {
            name: TextEdit::new(profile.name.clone()),
            tab_label: TextEdit::new(profile.tab_label.clone().unwrap_or_default()),
            tab_color: profile.tab_color,
            kind: profile.kind,
            host: TextEdit::new(profile.host.clone()),
            port: TextEdit::new(profile.port.to_string()),
            database: TextEdit::new(profile.database.clone()),
            username: TextEdit::new(profile.username.clone()),
            password: TextEdit::default(),
            password_cleared: false,
            ssl_mode: profile.ssl.mode,
            root_cert_path: TextEdit::new(
                profile
                    .ssl
                    .root_cert_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            read_only: profile.read_only,
            statement_timeout: TextEdit::new(profile.statement_timeout_ms.to_string()),
            connect_timeout: TextEdit::new(profile.connect_timeout_ms.to_string()),
            ssh_enabled: ssh.map(|tunnel| tunnel.enabled).unwrap_or(false),
            ssh_host: TextEdit::new(ssh.map(|tunnel| tunnel.host.clone()).unwrap_or_default()),
            ssh_port: TextEdit::new(
                ssh.map(|tunnel| tunnel.port)
                    .unwrap_or(DEFAULT_SSH_PORT)
                    .to_string(),
            ),
            ssh_username: TextEdit::new(
                ssh.map(|tunnel| tunnel.username.clone())
                    .unwrap_or_default(),
            ),
            ssh_auth,
            ssh_key_path: TextEdit::new(ssh_key_path),
            ssh_secret: TextEdit::default(),
            ssh_secret_cleared: false,
            saved: Some(profile.clone()),
            initial: empty_values(),
        };
        draft.initial = draft.values();
        draft
    }

    fn values(&self) -> FieldValues {
        FieldValues {
            name: self.name.text.clone(),
            tab_label: self.tab_label.text.clone(),
            tab_color: self.tab_color,
            kind: self.kind,
            host: self.host.text.clone(),
            port: self.port.text.clone(),
            database: self.database.text.clone(),
            username: self.username.text.clone(),
            password: self.password.text.clone(),
            ssl_mode: self.ssl_mode,
            root_cert_path: self.root_cert_path.text.clone(),
            read_only: self.read_only,
            statement_timeout: self.statement_timeout.text.clone(),
            connect_timeout: self.connect_timeout.text.clone(),
            ssh_enabled: self.ssh_enabled,
            ssh_host: self.ssh_host.text.clone(),
            ssh_port: self.ssh_port.text.clone(),
            ssh_username: self.ssh_username.text.clone(),
            ssh_auth: self.ssh_auth,
            ssh_key_path: self.ssh_key_path.text.clone(),
            ssh_secret: self.ssh_secret.text.clone(),
        }
    }

    pub fn is_new(&self) -> bool {
        self.saved.is_none()
    }

    pub fn saved(&self) -> Option<&ConnectionProfile> {
        self.saved.as_ref()
    }

    pub fn profile_id(&self) -> Option<Uuid> {
        self.saved.as_ref().map(|profile| profile.id)
    }

    pub fn verify_root(&self) -> bool {
        matches!(self.ssl_mode, SslMode::VerifyCa | SslMode::VerifyFull)
    }

    /// Trimmed root cert path when the SSL mode verifies certificates.
    pub fn normalized_root_cert(&self) -> Option<String> {
        if !self.verify_root() {
            return None;
        }
        let trimmed = self.root_cert_path.text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn parsed_port(&self) -> Option<u64> {
        parse_non_negative_int(&self.port.text)
    }

    fn parsed_statement_timeout(&self) -> Option<u64> {
        parse_non_negative_int(&self.statement_timeout.text)
    }

    fn parsed_connect_timeout(&self) -> Option<u64> {
        parse_non_negative_int(&self.connect_timeout.text)
    }

    fn parsed_ssh_port(&self) -> Option<u64> {
        parse_non_negative_int(&self.ssh_port.text)
    }

    pub fn ssh_port_valid(&self) -> bool {
        self.parsed_ssh_port()
            .is_some_and(|port| (1..=65535).contains(&port))
    }

    /// Effective SSH port: the typed valid port, else the saved port/22.
    pub fn effective_ssh_port(&self) -> u16 {
        if let Some(port) = self.parsed_ssh_port()
            && (1..=65535).contains(&port)
        {
            return port as u16;
        }
        self.saved
            .as_ref()
            .and_then(|profile| profile.ssh_tunnel.as_ref())
            .map(|tunnel| tunnel.port)
            .unwrap_or(DEFAULT_SSH_PORT)
    }

    /// Whether the form differs from the saved profile's fields (excluding secrets).
    fn field_dirty(&self) -> bool {
        let Some(saved) = self.saved.as_ref() else {
            return true;
        };
        let saved_ssh = saved.ssh_tunnel.as_ref();
        let saved_ssh_auth = saved_ssh
            .map(|tunnel| SshAuthKind::from_method(&tunnel.auth))
            .unwrap_or_default();
        let saved_ssh_key_path = match saved_ssh.map(|tunnel| &tunnel.auth) {
            Some(SshAuthMethod::PrivateKey { key_path }) => key_path.as_str(),
            _ => "",
        };
        let ssh_key_trimmed = self.ssh_key_path.text.trim();
        let saved_root = saved
            .ssl
            .root_cert_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        saved.name != self.name.text.trim()
            || saved.tab_label.as_deref().unwrap_or("") != self.tab_label.text.trim()
            || saved.tab_color != self.tab_color
            || saved.kind != self.kind
            || saved.host != self.host.text.trim()
            || Some(saved.port as u64) != self.parsed_port()
            || saved.database != self.database.text.trim()
            || saved.username != self.username.text.trim()
            || saved.ssl.mode != self.ssl_mode
            || saved_root != self.normalized_root_cert()
            || saved.read_only != self.read_only
            || Some(saved.statement_timeout_ms) != self.parsed_statement_timeout()
            || Some(saved.connect_timeout_ms) != self.parsed_connect_timeout()
            || saved_ssh.map(|tunnel| tunnel.enabled).unwrap_or(false) != self.ssh_enabled
            || saved_ssh.map(|tunnel| tunnel.host.as_str()).unwrap_or("")
                != self.ssh_host.text.trim()
            || saved_ssh
                .map(|tunnel| tunnel.port)
                .unwrap_or(DEFAULT_SSH_PORT)
                != self.effective_ssh_port()
            || saved_ssh
                .map(|tunnel| tunnel.username.as_str())
                .unwrap_or("")
                != self.ssh_username.text.trim()
            || saved_ssh_auth != self.ssh_auth
            || saved_ssh_key_path
                != if self.ssh_auth == SshAuthKind::PrivateKey {
                    ssh_key_trimmed
                } else {
                    ""
                }
    }

    fn new_draft_dirty(&self) -> bool {
        let now = self.values();
        now != self.initial
    }

    /// Whether the form should ask before closing (port of `dirty`).
    pub fn dirty(&self) -> bool {
        if self.is_new() {
            self.new_draft_dirty()
        } else {
            self.needs_save()
        }
    }

    /// Whether Save/Connect must write the profile to disk (port of `needsSave`).
    pub fn needs_save(&self) -> bool {
        if self.is_new() {
            return true;
        }
        self.field_dirty()
            || !self.password.text.is_empty()
            || self.password_cleared
            || !self.ssh_secret.text.is_empty()
            || self.ssh_secret_cleared
    }

    /// Password change to send with Save/Connect.
    pub fn password_update(&self) -> SecretUpdate {
        if self.is_new() {
            if self.password.text.is_empty() {
                SecretUpdate::Keep
            } else {
                SecretUpdate::Set(self.password.text.clone())
            }
        } else if self.password_cleared {
            SecretUpdate::Clear
        } else if !self.password.text.is_empty() {
            SecretUpdate::Set(self.password.text.clone())
        } else {
            SecretUpdate::Keep
        }
    }

    /// Explicit password for Test (None falls back to the stored secret).
    pub fn test_credential(&self) -> Option<String> {
        if !self.password.text.is_empty() {
            return Some(self.password.text.clone());
        }
        if !self.is_new() && self.password_cleared {
            // Explicit empty password: do not fall back to the stored secret.
            return Some(String::new());
        }
        None
    }

    /// SSH secret change to send with Save/Connect.
    pub fn ssh_secret_update(&self) -> SecretUpdate {
        if self.is_new() {
            if self.ssh_secret.text.is_empty() {
                SecretUpdate::Keep
            } else {
                SecretUpdate::Set(self.ssh_secret.text.clone())
            }
        } else if self.ssh_secret_cleared {
            SecretUpdate::Clear
        } else if !self.ssh_secret.text.is_empty() {
            SecretUpdate::Set(self.ssh_secret.text.clone())
        } else {
            SecretUpdate::Keep
        }
    }

    /// Explicit SSH secret for Test (None falls back to the stored secret).
    pub fn test_ssh_secret(&self) -> Option<String> {
        if !self.ssh_secret.text.is_empty() {
            return Some(self.ssh_secret.text.clone());
        }
        if !self.is_new() && self.ssh_secret_cleared {
            return Some(String::new());
        }
        None
    }

    /// Clear the stored password on save; test and connect use none until undone.
    pub fn clear_stored_password(&mut self) {
        self.password_cleared = true;
        self.password.replace_text("");
    }

    pub fn undo_clear_password(&mut self) {
        self.password_cleared = false;
    }

    pub fn clear_stored_ssh_secret(&mut self) {
        self.ssh_secret_cleared = true;
        self.ssh_secret.replace_text("");
    }

    pub fn undo_clear_ssh_secret(&mut self) {
        self.ssh_secret_cleared = false;
    }

    /// Called after the password field changed: typing un-clears the stored
    /// password removal.
    pub fn on_password_changed(&mut self) {
        if !self.password.text.is_empty() {
            self.password_cleared = false;
        }
    }

    pub fn on_ssh_secret_changed(&mut self) {
        if !self.ssh_secret.text.is_empty() {
            self.ssh_secret_cleared = false;
        }
    }

    /// Never keep a typed secret in the form after test (cleared flags stay).
    pub fn clear_secret_text(&mut self) {
        self.password.replace_text("");
        self.ssh_secret.replace_text("");
    }

    /// Save resets the fields and cleared flags.
    pub fn clear_secret_text_and_flags(&mut self) {
        self.password.replace_text("");
        self.password_cleared = false;
        self.ssh_secret.replace_text("");
        self.ssh_secret_cleared = false;
    }

    /// Changing the database kind updates the port and default username when
    /// they still hold the previous kind's defaults (port of
    /// `handleKindChange`).
    pub fn handle_kind_change(&mut self, next: DbKind, app_info: Option<&AppInfo>) {
        let previous_default = kind_default_port(self.kind, app_info);
        let next_default = kind_default_port(next, app_info);
        let previous_user = default_username(self.kind);
        let next_user = default_username(next);
        self.kind = next;
        let port = self.port.text.trim();
        if port.is_empty() || previous_default.is_some_and(|p| port == p.to_string()) {
            self.port
                .replace_text(next_default.map(|p| p.to_string()).unwrap_or_default());
        }
        let username = self.username.text.trim();
        if username.is_empty() || username == previous_user {
            self.username.replace_text(next_user);
        }
    }

    /// Validate the form and build the candidate profile (port of
    /// `validateForm`). The candidate is `None` when any field is invalid.
    pub fn validate(&self) -> (FormErrors, Option<ConnectionProfile>) {
        let mut errors = FormErrors::default();
        if self.name.text.trim().is_empty() {
            errors.name = Some(t!("manager.validation.name_required").into());
        }
        let tab_label = self.tab_label.text.trim();
        if tab_label.chars().count() > MAX_TAB_LABEL_CHARS {
            errors.tab_label = Some(tf!(
                "manager.validation.tab_label_length",
                max = MAX_TAB_LABEL_CHARS
            ));
        }
        if self.host.text.trim().is_empty() {
            errors.host = Some(t!("manager.validation.host_required").into());
        }
        if self.database.text.trim().is_empty() && self.kind != DbKind::MySql {
            errors.database = Some(t!("manager.validation.database_required").into());
        }
        if self.username.text.trim().is_empty() {
            errors.username = Some(t!("manager.validation.username_required").into());
        }
        let parsed_port = self.parsed_port();
        if !parsed_port.is_some_and(|port| (1..=65535).contains(&port)) {
            errors.port = Some(t!("manager.validation.port_range").into());
        }
        let parsed_statement = self.parsed_statement_timeout();
        if parsed_statement.is_none() {
            errors.statement_timeout = Some(t!("manager.validation.milliseconds").into());
        }
        let parsed_connect = self.parsed_connect_timeout();
        if parsed_connect.is_none() {
            errors.connect_timeout = Some(t!("manager.validation.milliseconds").into());
        }

        let saved_ssh = self.saved.as_ref().and_then(|p| p.ssh_tunnel.as_ref());
        let ssh_fields_untouched = !self.ssh_enabled
            && self.ssh_host.text.is_empty()
            && self.ssh_port.text == DEFAULT_SSH_PORT.to_string()
            && self.ssh_username.text.is_empty()
            && self.ssh_auth == SshAuthKind::default()
            && self.ssh_key_path.text.is_empty();
        let ssh_key_path_trimmed = self.ssh_key_path.text.trim();
        let ssh_port_valid = self.ssh_port_valid();
        let ssh_port = self.effective_ssh_port();
        let mut ssh_tunnel = None;
        if !(saved_ssh.is_none() && ssh_fields_untouched) {
            if self.ssh_enabled {
                if self.ssh_host.text.trim().is_empty() {
                    errors.ssh_host = Some(t!("manager.validation.ssh_host_required").into());
                }
                if self.ssh_username.text.trim().is_empty() {
                    errors.ssh_username =
                        Some(t!("manager.validation.ssh_username_required").into());
                }
                if self.ssh_auth == SshAuthKind::PrivateKey && ssh_key_path_trimmed.is_empty() {
                    errors.ssh_key_path =
                        Some(t!("manager.validation.ssh_key_path_required").into());
                }
                if !ssh_port_valid {
                    errors.ssh_port = Some(t!("manager.validation.ssh_port_range").into());
                }
            }
            ssh_tunnel = Some(SshTunnelConfig {
                enabled: self.ssh_enabled,
                host: self.ssh_host.text.trim().to_string(),
                port: ssh_port,
                username: self.ssh_username.text.trim().to_string(),
                auth: if self.ssh_auth == SshAuthKind::PrivateKey {
                    SshAuthMethod::PrivateKey {
                        key_path: ssh_key_path_trimmed.to_string(),
                    }
                } else {
                    SshAuthMethod::Password
                },
            });
        }

        if !errors.is_empty()
            || parsed_port.is_none()
            || parsed_statement.is_none()
            || parsed_connect.is_none()
        {
            return (errors, None);
        }
        let candidate = ConnectionProfile {
            id: self
                .saved
                .as_ref()
                .map(|profile| profile.id)
                .unwrap_or(NIL_ID),
            name: self.name.text.trim().to_string(),
            kind: self.kind,
            host: self.host.text.trim().to_string(),
            port: parsed_port.unwrap_or(0) as u16,
            database: self.database.text.trim().to_string(),
            username: self.username.text.trim().to_string(),
            ssl: SslConfig {
                mode: self.ssl_mode,
                root_cert_path: self.normalized_root_cert().map(PathBuf::from),
            },
            read_only: self.read_only,
            statement_timeout_ms: parsed_statement.unwrap_or(0),
            connect_timeout_ms: parsed_connect.unwrap_or(0),
            tab_label: (!tab_label.is_empty()).then(|| tab_label.to_string()),
            tab_color: self.tab_color,
            ssh_tunnel,
        };
        (errors, Some(candidate))
    }
}

fn empty_values() -> FieldValues {
    FieldValues {
        name: String::new(),
        tab_label: String::new(),
        tab_color: None,
        kind: DbKind::Postgres,
        host: String::new(),
        port: String::new(),
        database: String::new(),
        username: String::new(),
        password: String::new(),
        ssl_mode: SslMode::Prefer,
        root_cert_path: String::new(),
        read_only: true,
        statement_timeout: String::new(),
        connect_timeout: String::new(),
        ssh_enabled: false,
        ssh_host: String::new(),
        ssh_port: String::new(),
        ssh_username: String::new(),
        ssh_auth: SshAuthKind::default(),
        ssh_key_path: String::new(),
        ssh_secret: String::new(),
    }
}

/// Secret replacement/keep/clear decision (port of `PasswordUpdate` creation
/// in `ProfileForm.tsx`, kept testable without moving the secret into the
/// service-layer type first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretUpdate {
    Keep,
    Set(String),
    Clear,
}

impl SecretUpdate {
    pub fn into_password_update(self) -> PasswordUpdate {
        match self {
            SecretUpdate::Keep => PasswordUpdate::Keep,
            SecretUpdate::Set(value) => PasswordUpdate::Set { value },
            SecretUpdate::Clear => PasswordUpdate::Clear,
        }
    }
}

/// Display form of a command error (port of `DisplayError` in
/// `src/lib/errors.ts` and `ErrorDetails.tsx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayError {
    pub kind: String,
    pub message: String,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub position: Option<u32>,
}

impl DisplayError {
    pub fn from_command_error(error: &CommandError) -> Self {
        let dto = error.to_dto();
        // A database error's message is the server's own text.
        let message = if dto.kind == "database" {
            dto.message
        } else {
            localize_error(&dto.message).into_owned()
        };
        Self {
            kind: dto.kind,
            message,
            code: dto.code,
            detail: dto.detail,
            hint: dto.hint,
            position: dto.position,
        }
    }

    pub fn from_message(message: impl Into<String>) -> Self {
        Self {
            kind: "error".into(),
            message: localize_error(&message.into()).into_owned(),
            code: None,
            detail: None,
            hint: None,
            position: None,
        }
    }

    /// Short kind label from `ErrorDetails.tsx`.
    pub fn kind_label(&self) -> &str {
        match self.kind.as_str() {
            "config" => t!("errors.kind.config"),
            "unsupported" => t!("errors.kind.unsupported"),
            "connection" => t!("errors.kind.connection"),
            "tls" => t!("errors.kind.tls"),
            "database" => t!("errors.kind.database"),
            "readOnlyViolation" => t!("errors.kind.read_only"),
            "confirmationRequired" => t!("errors.kind.confirmation"),
            "cancelled" => t!("errors.kind.cancelled"),
            "timeout" => t!("errors.kind.timeout"),
            "sshConnect" => t!("errors.kind.ssh"),
            "sshAuth" => t!("errors.kind.ssh_auth"),
            "sshHostKeyMismatch" => t!("errors.kind.ssh_host_key"),
            "notFound" => t!("errors.kind.not_found"),
            "invalidInput" => t!("errors.kind.invalid_input"),
            "io" => t!("errors.kind.io"),
            "internal" => t!("errors.kind.internal"),
            "sessionNotFound" => t!("errors.kind.session"),
            "profileNotFound" => t!("errors.kind.profile"),
            "error" => t!("errors.kind.error"),
            other => other,
        }
    }

    /// Single-line summary: message plus SQLSTATE when present (port of
    /// `errorSummary`).
    pub fn summary(&self) -> String {
        match &self.code {
            Some(code) => format!("{} ({code})", self.message),
            None => self.message.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    Test,
    Save,
    Delete,
    Connect,
}

/// Result of a successful connection test, rendered in the form.
#[derive(Clone, Debug, PartialEq)]
pub struct TestResult {
    pub kind: DbKind,
    pub version: String,
    pub database: String,
    pub user: String,
    pub latency_ms: f64,
}

/// Connection manager UI state (two-pane dialog + confirmations).
pub struct ManagerState {
    pub selected_id: Option<Uuid>,
    pub draft: ProfileDraft,
    pub search: TextEdit,
    pub kind_select: SelectState,
    pub ssl_select: SelectState,
    pub tab_color_select: SelectState,
    pub busy: Option<Busy>,
    pub error: Option<DisplayError>,
    pub field_errors: FormErrors,
    pub test_result: Option<TestResult>,
    pub notice: Option<String>,
    pub host_key_forgotten: bool,
    pub host_key_forget_error: Option<DisplayError>,
    pub forgetting_host_key: bool,
    pub browsing_key: bool,
    /// Set while a Connect click is saving the profile first.
    pub pending_connect: bool,
    /// Profile id of a connect started from the manager.
    pub connect_waiting: Option<Uuid>,
    /// Whether the pending save started from a new profile.
    pub saving_was_new: bool,
    /// Live-session statement timeout editor.
    pub session_timeout: TextEdit,
    pub session_timeout_for: Option<Uuid>,
    pub session_timeout_pending: bool,
    pub session_timeout_error: Option<DisplayError>,
    pub session_timeout_notice: Option<String>,
}

impl Default for ManagerState {
    fn default() -> Self {
        Self {
            selected_id: None,
            draft: ProfileDraft::from_profile(None, None),
            search: TextEdit::default(),
            kind_select: SelectState::default(),
            ssl_select: SelectState::default(),
            tab_color_select: SelectState::default(),
            busy: None,
            error: None,
            field_errors: FormErrors::default(),
            test_result: None,
            notice: None,
            host_key_forgotten: false,
            host_key_forget_error: None,
            forgetting_host_key: false,
            browsing_key: false,
            pending_connect: false,
            connect_waiting: None,
            saving_was_new: false,
            session_timeout: TextEdit::default(),
            session_timeout_for: None,
            session_timeout_pending: false,
            session_timeout_error: None,
            session_timeout_notice: None,
        }
    }
}

impl ManagerState {
    fn reset_transient(&mut self) {
        self.field_errors = FormErrors::default();
        self.error = None;
        self.test_result = None;
        self.notice = None;
        self.host_key_forgotten = false;
        self.host_key_forget_error = None;
        self.forgetting_host_key = false;
        self.browsing_key = false;
        self.kind_select.close();
        self.ssl_select.close();
        self.tab_color_select.close();
        self.pending_connect = false;
        self.session_timeout_pending = false;
        self.session_timeout_error = None;
        self.session_timeout_notice = None;
    }

    /// Profiles matching the list search query (case-insensitive substring).
    pub fn visible_profiles<'a>(
        &self,
        profiles: &'a [ConnectionProfile],
    ) -> Vec<&'a ConnectionProfile> {
        let needle = self.search.text.trim().to_lowercase();
        if needle.is_empty() {
            return profiles.iter().collect();
        }
        profiles
            .iter()
            .filter(|profile| {
                let haystack = format!(
                    "{} {} {} {} {}",
                    profile.name,
                    profile.host,
                    profile.database,
                    profile.username,
                    db_kind_label(profile.kind)
                )
                .to_lowercase();
                haystack.contains(&needle)
            })
            .collect()
    }
}

impl AppState {
    /// Open the connection manager, selecting the active session's profile
    /// (or the first saved profile) on first open.
    pub fn open_manager(&mut self) {
        if !self.dialogs.contains(DialogId::ConnectionManager) {
            let selected = self.initial_manager_selection();
            let profile = selected.and_then(|id| self.conn.profile(id).cloned());
            self.manager.reset_transient();
            self.manager.busy = None;
            self.manager.connect_waiting = None;
            self.manager.search.replace_text("");
            self.reset_manager_draft(profile);
            self.sync_manager_session_timeout();
        }
        self.dialogs.open(DialogId::ConnectionManager);
    }

    /// Open the connection manager on a fresh new-profile draft.
    pub fn open_manager_new(&mut self) {
        self.manager.reset_transient();
        self.manager.busy = None;
        self.manager.connect_waiting = None;
        self.manager.search.replace_text("");
        self.manager.selected_id = None;
        self.manager.draft = ProfileDraft::from_profile(None, self.app_info.as_ref());
        self.manager.session_timeout_for = None;
        self.manager.session_timeout.replace_text("");
        self.dialogs.open(DialogId::ConnectionManager);
    }

    fn initial_manager_selection(&self) -> Option<Uuid> {
        if let Some(session) = self.conn.active()
            && self.conn.profile(session.profile_id).is_some()
        {
            return Some(session.profile_id);
        }
        self.conn.profiles.first().map(|profile| profile.id)
    }

    fn reset_manager_draft(&mut self, profile: Option<ConnectionProfile>) {
        self.manager.selected_id = profile.as_ref().map(|profile| profile.id);
        self.manager.draft = ProfileDraft::from_profile(profile.as_ref(), self.app_info.as_ref());
        self.manager.reset_transient();
    }

    fn sync_manager_session_timeout(&mut self) {
        let session = self
            .manager
            .selected_id
            .and_then(|id| self.conn.session_for_profile(id).cloned());
        if let Some(session) = session {
            let ms = self
                .conn
                .session_timeouts
                .get(&session.session_id)
                .copied()
                .or_else(|| {
                    self.conn
                        .profile(session.profile_id)
                        .map(|profile| profile.statement_timeout_ms)
                })
                .unwrap_or(DEFAULT_STATEMENT_TIMEOUT_MS);
            self.manager.session_timeout_for = Some(session.session_id);
            self.manager.session_timeout.replace_text(ms.to_string());
            self.manager.session_timeout_error = None;
            self.manager.session_timeout_notice = None;
        } else {
            self.manager.session_timeout_for = None;
            self.manager.session_timeout.replace_text("");
            self.manager.session_timeout_error = None;
            self.manager.session_timeout_notice = None;
        }
    }

    /// Select a saved profile in the list (resets the form with a fresh draft).
    pub fn select_manager_profile(&mut self, id: Uuid) {
        if self.manager.busy.is_some() {
            return;
        }
        let profile = self.conn.profile(id).cloned();
        if profile.is_none() {
            return;
        }
        self.reset_manager_draft(profile);
        self.sync_manager_session_timeout();
    }

    /// New button: empty draft, no selected profile.
    pub fn new_manager_profile(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        self.reset_manager_draft(None);
        self.sync_manager_session_timeout();
    }

    /// Close request from the dialog's X, outside click, or Escape:
    /// prompts when the form has unsaved changes.
    pub fn request_manager_close(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        if self.manager.draft.dirty() {
            self.dialogs.open(DialogId::ConfirmDiscard);
        } else {
            self.close_manager_now();
        }
    }

    /// Close the manager (and any nested confirmations) immediately.
    pub fn close_manager_now(&mut self) {
        self.manager.draft.clear_secret_text_and_flags();
        self.manager.busy = None;
        self.manager.pending_connect = false;
        self.manager.connect_waiting = None;
        self.manager.kind_select.close();
        self.manager.ssl_select.close();
        self.manager.tab_color_select.close();
        self.dialogs.close(DialogId::ConfirmDiscard);
        self.dialogs.close(DialogId::ConfirmWrites);
        self.dialogs.close(DialogId::ConfirmDelete);
        self.dialogs.close(DialogId::ConnectionManager);
    }

    /// "Keep editing" in the discard confirmation.
    pub fn manager_confirm_discard_cancelled(&mut self) {
        self.dialogs.close(DialogId::ConfirmDiscard);
    }

    /// "Discard" in the close confirmation.
    pub fn manager_confirm_discard_accepted(&mut self) {
        self.dialogs.close(DialogId::ConfirmDiscard);
        self.close_manager_now();
    }

    /// Clicking the "Allow writes" switch: turning writes on asks first.
    pub fn manager_toggle_writes_requested(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        if self.manager.draft.read_only {
            self.dialogs.open(DialogId::ConfirmWrites);
        } else {
            self.manager.draft.read_only = true;
        }
    }

    pub fn manager_confirm_writes_cancelled(&mut self) {
        self.dialogs.close(DialogId::ConfirmWrites);
    }

    pub fn manager_confirm_writes_accepted(&mut self) {
        self.dialogs.close(DialogId::ConfirmWrites);
        if self.manager.busy.is_none() {
            self.manager.draft.read_only = false;
        }
    }

    pub fn manager_kind_changed(&mut self, id: &str) {
        if self.manager.busy.is_some() {
            return;
        }
        let Some(kind) = kind_options(self.app_info.as_ref())
            .into_iter()
            .find(|entry| kind_id(entry.kind) == id)
            .map(|entry| entry.kind)
        else {
            return;
        };
        self.manager
            .draft
            .handle_kind_change(kind, self.app_info.as_ref());
        self.manager.kind_select.close();
    }

    pub fn manager_ssl_changed(&mut self, id: &str) {
        if let Some(mode) = parse_ssl_mode(id) {
            self.manager.draft.ssl_mode = mode;
        }
        self.manager.ssl_select.close();
    }

    /// Choice in the tab colour list: `"none"` or a [`TabColor::id`].
    pub fn manager_tab_color_changed(&mut self, id: &str) {
        if id == "none" {
            self.manager.draft.tab_color = None;
        } else if let Some(color) = TabColor::ALL.into_iter().find(|color| color.id() == id) {
            self.manager.draft.tab_color = Some(color);
        }
        self.manager.tab_color_select.close();
    }

    fn manager_valid_candidate(&mut self) -> Option<ConnectionProfile> {
        self.manager.error = None;
        self.manager.notice = None;
        self.manager.test_result = None;
        self.manager.host_key_forgotten = false;
        self.manager.host_key_forget_error = None;
        let (errors, candidate) = self.manager.draft.validate();
        self.manager.field_errors = errors;
        candidate
    }

    /// Test the connection without saving.
    pub fn manager_test(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        let Some(candidate) = self.manager_valid_candidate() else {
            return;
        };
        let password = self.manager.draft.test_credential();
        let ssh_secret = self.manager.draft.test_ssh_secret();
        self.manager.busy = Some(Busy::Test);
        let core = Arc::clone(&self.core);
        bridge::run_latest(&self.test_task, (), move |()| async move {
            let started = std::time::Instant::now();
            let result = service::profile_test(&core, candidate, password, ssh_secret).await;
            (result, started.elapsed().as_secs_f64() * 1000.0)
        });
    }

    /// Save the profile form.
    pub fn manager_save(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        let Some(candidate) = self.manager_valid_candidate() else {
            return;
        };
        let password = self.manager.draft.password_update().into_password_update();
        let ssh_secret = self
            .manager
            .draft
            .ssh_secret_update()
            .into_password_update();
        self.manager.saving_was_new = self.manager.draft.is_new();
        self.manager.pending_connect = false;
        self.manager.busy = Some(Busy::Save);
        let core = Arc::clone(&self.core);
        let mcp = self.mcp.clone();
        bridge::run_latest(&self.save_task, (), move |()| async move {
            service::profile_save(&core, &mcp, candidate, password, ssh_secret).await
        });
    }

    /// Connect with the current form: save first when new or changed.
    pub fn manager_connect(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        let Some(candidate) = self.manager_valid_candidate() else {
            return;
        };
        let must_save = self.manager.draft.is_new() || self.manager.draft.needs_save();
        if !must_save {
            self.manager.busy = Some(Busy::Connect);
            self.manager.connect_waiting = None;
            self.start_connect_from_manager(candidate.id);
            return;
        }
        let password = self.manager.draft.password_update().into_password_update();
        let ssh_secret = self
            .manager
            .draft
            .ssh_secret_update()
            .into_password_update();
        self.manager.saving_was_new = self.manager.draft.is_new();
        self.manager.pending_connect = true;
        self.manager.busy = Some(Busy::Connect);
        let core = Arc::clone(&self.core);
        let mcp = self.mcp.clone();
        bridge::run_latest(&self.save_task, (), move |()| async move {
            service::profile_save(&core, &mcp, candidate, password, ssh_secret).await
        });
    }

    /// Start connecting a saved profile for the manager (reuses an existing
    /// session for the profile, matching `connectionStore.connect`).
    fn start_connect_from_manager(&mut self, profile_id: Uuid) {
        if let Some(existing) = self
            .conn
            .session_for_profile(profile_id)
            .map(|session| session.session_id)
        {
            self.activate_session(existing);
            self.manager.busy = None;
            self.close_manager_now();
            return;
        }
        self.manager.busy = Some(Busy::Connect);
        self.manager.connect_waiting = Some(profile_id);
        self.connect_profile(profile_id);
    }

    pub fn manager_delete_requested(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        if self.manager.draft.saved().is_some() {
            self.dialogs.open(DialogId::ConfirmDelete);
        }
    }

    pub fn manager_confirm_delete_cancelled(&mut self) {
        self.dialogs.close(DialogId::ConfirmDelete);
    }

    pub fn manager_confirm_delete_accepted(&mut self) {
        if self.manager.busy.is_some() {
            return;
        }
        let Some(profile) = self.manager.draft.saved().cloned() else {
            return;
        };
        self.manager.error = None;
        self.manager.notice = None;
        self.manager.test_result = None;
        self.manager.busy = Some(Busy::Delete);
        let core = Arc::clone(&self.core);
        let mcp = self.mcp.clone();
        bridge::run_latest(&self.delete_task, profile.id, move |id| async move {
            let result = service::profile_delete(&core, &mcp, id).await;
            (id, result)
        });
    }

    /// Browse for the SSH private key file with the native file dialog.
    pub fn manager_browse_key(&mut self, tx: &mut Tx) {
        if self.manager.busy.is_some() || self.manager.browsing_key {
            return;
        }
        self.manager.browsing_key = true;
        let options = rune::FileDialogOptions {
            title: t!("manager.file_dialog.ssh_key_title").into(),
            ..Default::default()
        };
        tx.open_file(options, |s: &mut AppState, result, tx| {
            s.manager.browsing_key = false;
            match result {
                Ok(Some(path)) => {
                    s.manager
                        .draft
                        .ssh_key_path
                        .replace_text(&*path.to_string_lossy());
                }
                Ok(None) => {}
                Err(err) => {
                    s.manager.error = Some(DisplayError::from_message(err.to_string()));
                }
            }
            tx.instant();
        });
    }

    /// Forget the saved SSH host key for the tunnel's host and port.
    pub fn manager_forget_host_key(&mut self) {
        if self.manager.forgetting_host_key {
            return;
        }
        let host = self.manager.draft.ssh_host.text.trim().to_string();
        let port = self.manager.draft.effective_ssh_port();
        self.manager.forgetting_host_key = true;
        self.manager.host_key_forget_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(&self.forget_task, (), move |()| async move {
            service::ssh_forget_host_key(&core, host, port).await
        });
    }

    /// Apply the live-session statement timeout for the selected profile's
    /// session.
    pub fn manager_apply_session_timeout(&mut self) {
        if self.manager.session_timeout_pending {
            return;
        }
        let Some(session_id) = self.manager.session_timeout_for else {
            return;
        };
        self.manager.session_timeout_notice = None;
        let Some(ms) = parse_non_negative_int(&self.manager.session_timeout.text) else {
            self.manager.session_timeout_error = Some(DisplayError::from_message(t!(
                "manager.session_timeout.invalid"
            )));
            return;
        };
        if ms > MAX_SESSION_TIMEOUT_MS {
            self.manager.session_timeout_error = Some(DisplayError::from_message(t!(
                "manager.session_timeout.too_large"
            )));
            return;
        }
        self.manager.session_timeout_error = None;
        self.manager.session_timeout_pending = true;
        let core = Arc::clone(&self.core);
        bridge::run_latest(&self.timeout_task, (), move |()| async move {
            let result = service::session_set_statement_timeout(&core, session_id, ms).await;
            (session_id, ms, result)
        });
    }

    /// Apply async connection-manager results on the UI thread.
    pub(crate) fn poll_manager(&mut self) -> bool {
        let mut changed = false;

        if let Some(result) = self.save_task.take() {
            changed = true;
            let was_connect = self.manager.pending_connect;
            let was_new = self.manager.saving_was_new;
            self.manager.pending_connect = false;
            match result {
                Ok(saved) => {
                    self.manager.draft.clear_secret_text_and_flags();
                    self.conn.upsert_profile(saved.clone());
                    self.manager.busy = None;
                    self.reset_manager_draft(Some(saved.clone()));
                    self.sync_manager_session_timeout();
                    if was_connect {
                        self.manager.busy = Some(Busy::Connect);
                        self.start_connect_from_manager(saved.id);
                    } else {
                        self.manager.notice = Some(if was_new {
                            t!("manager.notice.profile_saved").into()
                        } else {
                            t!("manager.notice.changes_saved").into()
                        });
                    }
                }
                Err(err) => {
                    if was_connect {
                        self.manager.draft.clear_secret_text();
                    } else {
                        self.manager.draft.clear_secret_text_and_flags();
                    }
                    self.manager.busy = None;
                    self.manager.error = Some(DisplayError::from_command_error(&err));
                }
            }
        }

        if let Some((id, result)) = self.delete_task.take() {
            changed = true;
            self.manager.busy = None;
            match result {
                Ok(()) => {
                    self.conn.profiles.retain(|profile| profile.id != id);
                    self.remove_sessions_for_profile(id);
                    self.dialogs.close(DialogId::ConfirmDelete);
                    let next = self.conn.profiles.first().cloned();
                    self.reset_manager_draft(next);
                    self.sync_manager_session_timeout();
                }
                Err(err) => {
                    self.dialogs.close(DialogId::ConfirmDelete);
                    self.manager.error = Some(DisplayError::from_command_error(&err));
                }
            }
        }

        if let Some((result, latency_ms)) = self.test_task.take() {
            changed = true;
            self.manager.busy = None;
            self.manager.draft.clear_secret_text();
            match result {
                Ok(info) => {
                    self.manager.error = None;
                    self.manager.test_result = Some(TestResult {
                        kind: info.kind,
                        version: info.version,
                        database: info.database,
                        user: info.user,
                        latency_ms,
                    });
                }
                Err(err) => {
                    self.manager.test_result = None;
                    self.manager.error = Some(DisplayError::from_command_error(&err));
                }
            }
        }

        if let Some(result) = self.forget_task.take() {
            changed = true;
            self.manager.forgetting_host_key = false;
            match result {
                Ok(_) => {
                    self.manager.host_key_forgotten = true;
                    self.manager.host_key_forget_error = None;
                }
                Err(err) => {
                    self.manager.host_key_forget_error =
                        Some(DisplayError::from_command_error(&err));
                }
            }
        }

        if let Some((session_id, ms, result)) = self.timeout_task.take() {
            changed = true;
            self.manager.session_timeout_pending = false;
            match result {
                Ok(()) => {
                    self.conn.session_timeouts.insert(session_id, ms);
                    if self.manager.session_timeout_for == Some(session_id) {
                        self.manager.session_timeout_error = None;
                        self.manager.session_timeout_notice =
                            Some(t!("manager.session_timeout.applied").into());
                    }
                }
                Err(err) => {
                    if self.manager.session_timeout_for == Some(session_id) {
                        self.manager.session_timeout_error =
                            Some(DisplayError::from_command_error(&err));
                        self.manager.session_timeout_notice = None;
                    }
                }
            }
        }

        changed
    }
}

/// Select option id for a database kind.
pub fn kind_id(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Postgres => "postgres",
        DbKind::MySql => "mysql",
        DbKind::Sqlite => "sqlite",
        DbKind::Mssql => "mssql",
    }
}

/// Select option id for an SSL mode.
pub fn ssl_mode_id(mode: SslMode) -> &'static str {
    ssl_mode_label(mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::DEFAULT_STATEMENT_TIMEOUT_MS;

    fn profile() -> ConnectionProfile {
        ConnectionProfile {
            id: Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111),
            name: "Test DB".into(),
            kind: DbKind::Postgres,
            host: "localhost".into(),
            port: 5432,
            database: "appdb".into(),
            username: "postgres".into(),
            ssl: SslConfig {
                mode: SslMode::Prefer,
                root_cert_path: None,
            },
            read_only: true,
            statement_timeout_ms: 30_000,
            connect_timeout_ms: 10_000,
            tab_label: None,
            tab_color: None,
            ssh_tunnel: None,
        }
    }

    fn app_info() -> AppInfo {
        AppInfo {
            version: "0.1.0".into(),
            available_kinds: vec![DbKindInfo {
                kind: DbKind::Postgres,
                badge: "PG".into(),
                available: true,
                default_port: Some(5432),
            }],
        }
    }

    fn draft_existing() -> ProfileDraft {
        ProfileDraft::from_profile(Some(&profile()), Some(&app_info()))
    }

    fn enable_tunnel(draft: &mut ProfileDraft) {
        draft.ssh_enabled = true;
    }

    fn fill_tunnel_basics(draft: &mut ProfileDraft, host: &str, port: &str, username: &str) {
        draft.ssh_host.replace_text(host);
        draft.ssh_port.replace_text(port);
        draft.ssh_username.replace_text(username);
    }

    #[test]
    fn ssh_fields_validate_host_username_key_and_port() {
        let mut draft = draft_existing();
        enable_tunnel(&mut draft);
        draft.ssh_auth = SshAuthKind::PrivateKey;
        draft.ssh_port.replace_text("70000");
        let (errors, candidate) = draft.validate();
        assert_eq!(errors.ssh_host.as_deref(), Some("SSH host is required."));
        assert_eq!(
            errors.ssh_username.as_deref(),
            Some("SSH username is required.")
        );
        assert_eq!(
            errors.ssh_key_path.as_deref(),
            Some("Private key path is required.")
        );
        assert_eq!(
            errors.ssh_port.as_deref(),
            Some("SSH port must be 1–65535.")
        );
        assert!(candidate.is_none());
    }

    #[test]
    fn saves_tunnel_and_sets_typed_ssh_secret() {
        let mut draft = draft_existing();
        enable_tunnel(&mut draft);
        fill_tunnel_basics(&mut draft, "jump.example.com", "2222", "deploy");
        draft.ssh_auth = SshAuthKind::Password;
        draft.ssh_secret.replace_text("s3cret");
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        let candidate = candidate.unwrap();
        assert_eq!(
            candidate.ssh_tunnel,
            Some(SshTunnelConfig {
                enabled: true,
                host: "jump.example.com".into(),
                port: 2222,
                username: "deploy".into(),
                auth: SshAuthMethod::Password,
            })
        );
        assert_eq!(draft.password_update(), SecretUpdate::Keep);
        assert_eq!(
            draft.ssh_secret_update(),
            SecretUpdate::Set("s3cret".into())
        );
    }

    #[test]
    fn new_tunnels_default_to_a_private_key_and_saved_ones_keep_their_method() {
        let fresh = ProfileDraft::from_profile(None, Some(&app_info()));
        assert_eq!(fresh.ssh_auth, SshAuthKind::PrivateKey);
        assert_eq!(draft_existing().ssh_auth, SshAuthKind::PrivateKey);

        let mut saved = profile();
        saved.ssh_tunnel = Some(SshTunnelConfig {
            enabled: true,
            host: "jump.example.com".into(),
            port: 22,
            username: "deploy".into(),
            auth: SshAuthMethod::Password,
        });
        let draft = ProfileDraft::from_profile(Some(&saved), Some(&app_info()));
        assert_eq!(draft.ssh_auth, SshAuthKind::Password);
        assert!(!draft.dirty());
    }

    #[test]
    fn saves_private_key_auth_and_keeps_secret_when_empty() {
        let mut draft = draft_existing();
        enable_tunnel(&mut draft);
        fill_tunnel_basics(&mut draft, "jump.example.com", "2222", "deploy");
        draft.ssh_auth = SshAuthKind::PrivateKey;
        draft.ssh_key_path.replace_text("~/.ssh/id_ed25519");
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        assert_eq!(
            candidate.unwrap().ssh_tunnel.unwrap().auth,
            SshAuthMethod::PrivateKey {
                key_path: "~/.ssh/id_ed25519".into()
            }
        );
        assert_eq!(draft.ssh_secret_update(), SecretUpdate::Keep);
    }

    #[test]
    fn clears_stored_ssh_secret_when_requested() {
        let mut draft = draft_existing();
        enable_tunnel(&mut draft);
        fill_tunnel_basics(&mut draft, "jump.example.com", "2222", "deploy");
        draft.clear_stored_ssh_secret();
        assert_eq!(draft.ssh_secret_update(), SecretUpdate::Clear);
        assert_eq!(draft.test_ssh_secret().as_deref(), Some(""));
        draft.ssh_secret.replace_text("new");
        draft.on_ssh_secret_changed();
        assert!(!draft.ssh_secret_cleared);
        assert_eq!(draft.ssh_secret_update(), SecretUpdate::Set("new".into()));
    }

    #[test]
    fn keeps_typed_ssh_values_when_tunnel_disabled_again() {
        let mut draft = draft_existing();
        enable_tunnel(&mut draft);
        fill_tunnel_basics(&mut draft, "jump.example.com", "2222", "deploy");
        draft.ssh_enabled = false;
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        assert_eq!(
            candidate.unwrap().ssh_tunnel,
            Some(SshTunnelConfig {
                enabled: false,
                host: "jump.example.com".into(),
                port: 2222,
                username: "deploy".into(),
                auth: SshAuthMethod::PrivateKey {
                    key_path: String::new()
                },
            })
        );
    }

    #[test]
    fn test_uses_typed_ssh_secret_and_null_password() {
        let mut draft = draft_existing();
        enable_tunnel(&mut draft);
        fill_tunnel_basics(&mut draft, "jump.example.com", "2222", "deploy");
        draft.ssh_secret.replace_text("s3cret");
        assert_eq!(draft.test_credential(), None);
        assert_eq!(draft.test_ssh_secret().as_deref(), Some("s3cret"));
    }

    #[test]
    fn marks_dirty_after_editing_ssh_fields() {
        let mut draft = draft_existing();
        assert!(!draft.dirty());
        enable_tunnel(&mut draft);
        draft.ssh_host.replace_text("jump.example.com");
        assert!(draft.dirty());
    }

    #[test]
    fn untouched_new_draft_is_clean_and_edited_new_draft_is_dirty() {
        let mut draft = ProfileDraft::from_profile(None, Some(&app_info()));
        assert!(!draft.dirty());
        assert!(draft.needs_save());
        draft.name.replace_text("Draft DB");
        assert!(draft.dirty());
    }

    #[test]
    fn tab_label_is_trimmed_and_empty_becomes_none() {
        let mut draft = draft_existing();
        draft.tab_label.replace_text("  PROD  ");
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        assert_eq!(candidate.unwrap().tab_label.as_deref(), Some("PROD"));

        for empty in ["", "   "] {
            draft.tab_label.replace_text(empty);
            let (errors, candidate) = draft.validate();
            assert!(errors.is_empty());
            assert_eq!(candidate.unwrap().tab_label, None);
        }
    }

    #[test]
    fn tab_label_is_limited_to_twelve_characters() {
        let mut draft = draft_existing();
        for label in ["abcdefghijkl", "ÄÖÜäöüß€éèêë", "  abcdefghijkl  "] {
            draft.tab_label.replace_text(label);
            let (errors, candidate) = draft.validate();
            assert_eq!(errors.tab_label, None, "{label}");
            assert_eq!(candidate.unwrap().tab_label.as_deref(), Some(label.trim()));
        }
        for label in ["abcdefghijklm", "ÄÖÜäöüß€éèêëî"] {
            draft.tab_label.replace_text(label);
            let (errors, candidate) = draft.validate();
            assert_eq!(
                errors.tab_label.as_deref(),
                Some("Tab label must be at most 12 characters."),
                "{label}"
            );
            assert!(!errors.is_empty());
            assert!(candidate.is_none());
        }
    }

    #[test]
    fn tab_label_edit_marks_dirty_and_reload_is_clean() {
        let mut draft = draft_existing();
        draft.tab_label.replace_text("PROD");
        assert!(draft.dirty());
        assert!(draft.needs_save());

        let saved = draft.validate().1.unwrap();
        let mut reloaded = ProfileDraft::from_profile(Some(&saved), Some(&app_info()));
        assert_eq!(reloaded.tab_label.text, "PROD");
        assert!(!reloaded.dirty());

        reloaded.tab_label.replace_text("");
        assert!(reloaded.dirty());

        let mut new_draft = ProfileDraft::from_profile(None, Some(&app_info()));
        new_draft.tab_label.replace_text("DEV");
        assert!(new_draft.dirty());
    }

    #[test]
    fn tab_color_marks_dirty_and_reload_keeps_it() {
        let mut new_draft = ProfileDraft::from_profile(None, Some(&app_info()));
        new_draft.tab_color = Some(TabColor::Red);
        assert!(new_draft.dirty());

        let mut draft = draft_existing();
        draft.tab_color = Some(TabColor::Blue);
        assert!(draft.dirty());
        assert!(draft.needs_save());

        let saved = draft.validate().1.unwrap();
        let mut reloaded = ProfileDraft::from_profile(Some(&saved), Some(&app_info()));
        assert_eq!(reloaded.tab_color, Some(TabColor::Blue));
        assert!(!reloaded.dirty());

        reloaded.tab_color = None;
        assert!(reloaded.dirty());
    }

    #[test]
    fn tab_color_is_kept_without_a_label() {
        let mut draft = draft_existing();
        draft.tab_color = Some(TabColor::Green);
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        let candidate = candidate.unwrap();
        assert_eq!(candidate.tab_label, None);
        assert_eq!(candidate.tab_color, Some(TabColor::Green));
    }

    #[test]
    fn password_keep_replace_clear_semantics() {
        let mut draft = draft_existing();
        assert_eq!(draft.password_update(), SecretUpdate::Keep);
        draft.password.replace_text("newpass");
        draft.on_password_changed();
        assert_eq!(draft.password_update(), SecretUpdate::Set("newpass".into()));
        assert_eq!(draft.test_credential().as_deref(), Some("newpass"));
        draft.clear_stored_password();
        assert_eq!(draft.password_update(), SecretUpdate::Clear);
        assert_eq!(draft.test_credential().as_deref(), Some(""));
        draft.undo_clear_password();
        assert_eq!(draft.password_update(), SecretUpdate::Keep);
        assert_eq!(draft.test_credential(), None);

        let mut fresh = ProfileDraft::from_profile(None, Some(&app_info()));
        assert_eq!(fresh.password_update(), SecretUpdate::Keep);
        fresh.password.replace_text("first");
        assert_eq!(fresh.password_update(), SecretUpdate::Set("first".into()));
        fresh.ssh_secret.replace_text("secret");
        assert_eq!(
            fresh.ssh_secret_update(),
            SecretUpdate::Set("secret".into())
        );
    }

    #[test]
    fn validation_reports_required_fields_and_timeouts() {
        let mut draft = ProfileDraft::from_profile(None, Some(&app_info()));
        draft.name.replace_text(" ");
        draft.host.replace_text("");
        draft.database.replace_text("");
        draft.username.replace_text("");
        draft.port.replace_text("70000");
        draft.statement_timeout.replace_text("abc");
        draft.connect_timeout.replace_text("-1");
        let (errors, candidate) = draft.validate();
        assert_eq!(errors.name.as_deref(), Some("Name is required."));
        assert_eq!(errors.host.as_deref(), Some("Host is required."));
        assert_eq!(errors.database.as_deref(), Some("Database is required."));
        assert_eq!(errors.username.as_deref(), Some("Username is required."));
        assert_eq!(errors.port.as_deref(), Some("Port must be 1–65535."));
        assert_eq!(
            errors.statement_timeout.as_deref(),
            Some("Enter milliseconds ≥ 0.")
        );
        assert_eq!(
            errors.connect_timeout.as_deref(),
            Some("Enter milliseconds ≥ 0.")
        );
        assert!(candidate.is_none());
    }

    #[test]
    fn serializes_ssl_root_certificate_only_for_verify_modes() {
        let mut draft = draft_existing();
        draft.root_cert_path.replace_text("  /certs/ca.pem  ");
        let (_, candidate) = draft.validate();
        assert_eq!(candidate.unwrap().ssl.root_cert_path, None);
        draft.ssl_mode = SslMode::VerifyFull;
        let (_, candidate) = draft.validate();
        assert_eq!(
            candidate.unwrap().ssl.root_cert_path,
            Some(PathBuf::from("/certs/ca.pem"))
        );
        draft.root_cert_path.replace_text("   ");
        let (_, candidate) = draft.validate();
        assert_eq!(candidate.unwrap().ssl.root_cert_path, None);
    }

    #[test]
    fn kind_change_updates_port_only_when_it_matches_previous_default() {
        let info = app_info();
        let mut draft = draft_existing();
        assert_eq!(draft.port.text, "5432");
        draft.handle_kind_change(DbKind::MySql, Some(&info));
        assert_eq!(draft.kind, DbKind::MySql);
        assert_eq!(draft.port.text, "3306");
        assert_eq!(draft.username.text, "root");
        draft.port.replace_text("6543");
        draft.handle_kind_change(DbKind::Postgres, Some(&info));
        assert_eq!(draft.port.text, "6543");
        assert_eq!(draft.username.text, "postgres");
    }

    #[test]
    fn fallback_kind_options_mark_mysql_available_with_3306() {
        let options = kind_options(None);
        let mysql = options
            .iter()
            .find(|entry| entry.kind == DbKind::MySql)
            .expect("MySQL kind option");
        assert!(mysql.available);
        assert_eq!(mysql.badge, "MY");
        assert_eq!(mysql.default_port, Some(3306));
        assert_eq!(db_kind_label(DbKind::MySql), "MySQL");
        assert_eq!(default_username(DbKind::MySql), "root");
        assert_eq!(default_username(DbKind::Postgres), "postgres");
    }

    #[test]
    fn switching_to_mysql_sets_port_root_and_allows_an_empty_database() {
        let info = app_info();
        let mut draft = ProfileDraft::from_profile(None, Some(&info));
        draft.name.replace_text("Local MySQL");
        draft.host.replace_text("localhost");
        assert_eq!(draft.username.text, "postgres");
        draft.handle_kind_change(DbKind::MySql, Some(&info));
        assert_eq!(draft.kind, DbKind::MySql);
        assert_eq!(draft.port.text, "3306");
        assert_eq!(draft.username.text, "root");
        draft.database.replace_text("");
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        let candidate = candidate.unwrap();
        assert_eq!(candidate.kind, DbKind::MySql);
        assert_eq!(candidate.database, "");
        assert_eq!(candidate.username, "root");
        assert_eq!(candidate.port, 3306);
    }

    #[test]
    fn ssh_fields_untouched_keeps_no_tunnel_for_a_new_profile() {
        let mut draft = ProfileDraft::from_profile(None, Some(&app_info()));
        draft.name.replace_text("New");
        draft.database.replace_text("db");
        draft.username.replace_text("user");
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        assert_eq!(candidate.unwrap().ssh_tunnel, None);
    }

    #[test]
    fn existing_profile_untouched_is_clean_and_serializes_identical_fields() {
        let draft = draft_existing();
        assert!(!draft.dirty());
        let (errors, candidate) = draft.validate();
        assert!(errors.is_empty());
        assert_eq!(candidate.unwrap(), profile());
    }

    #[test]
    fn statement_timeout_defaults_match_the_backend() {
        let draft = ProfileDraft::from_profile(None, Some(&app_info()));
        assert_eq!(draft.statement_timeout.text, "30000");
        assert_eq!(DEFAULT_STATEMENT_TIMEOUT_MS, 30_000);
    }

    #[test]
    fn display_error_kind_labels_and_summary() {
        let err = DisplayError {
            kind: "database".into(),
            message: "relation missing".into(),
            code: Some("42P01".into()),
            detail: None,
            hint: None,
            position: Some(7),
        };
        assert_eq!(err.kind_label(), "database");
        assert_eq!(err.summary(), "relation missing (42P01)");
        let mism = DisplayError {
            kind: "sshHostKeyMismatch".into(),
            ..err
        };
        assert_eq!(mism.kind_label(), "ssh host key");
    }
}
