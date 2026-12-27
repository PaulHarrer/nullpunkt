//! Connection profiles, access modes, TLS/SSH settings and query limits.
//!
//! Security property: [`ConnectionProfile`] deliberately has **no password
//! field**. Secrets are stored and passed separately as a [`secrecy::SecretString`]
//! (only when a connection is opened) and never serialized with the profile.

use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::error::DbError;
use crate::kind::DbKind;

/// Default `statement_timeout` applied to new sessions (0 would disable it).
pub const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 30_000;
/// Default TCP/TLS connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 10_000;
/// Default maximum rows returned by a single statement.
pub const DEFAULT_MAX_ROWS: usize = 500;
/// Hard upper bound for rows returned per statement, regardless of requests.
pub const HARD_MAX_ROWS: usize = 100_000;
/// Default maximum characters per cell before truncation.
pub const DEFAULT_MAX_CELL_CHARS: usize = 10_000;

/// Whether a session may modify data.
///
/// Serialized as `"read_only"` / `"read_write"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
}

impl AccessMode {
    pub const fn is_read_only(self) -> bool {
        matches!(self, AccessMode::ReadOnly)
    }
}

/// TLS negotiation and verification mode for a connection.
///
/// Mirrors libpq semantics: `prefer` and `require` encrypt but do not verify
/// certificates; `verify-ca` verifies the certificate chain but not the
/// hostname; `verify-full` verifies both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

/// Colour of a connection's tab label chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabColor {
    Red,
    Orange,
    Yellow,
    Green,
    Cyan,
    Blue,
    Purple,
    Pink,
}

impl TabColor {
    pub const ALL: [TabColor; 8] = [
        TabColor::Red,
        TabColor::Orange,
        TabColor::Yellow,
        TabColor::Green,
        TabColor::Cyan,
        TabColor::Blue,
        TabColor::Purple,
        TabColor::Pink,
    ];

    /// Stable identifier, identical to the serialized value.
    pub const fn id(self) -> &'static str {
        match self {
            TabColor::Red => "red",
            TabColor::Orange => "orange",
            TabColor::Yellow => "yellow",
            TabColor::Green => "green",
            TabColor::Cyan => "cyan",
            TabColor::Blue => "blue",
            TabColor::Purple => "purple",
            TabColor::Pink => "pink",
        }
    }

    /// Human-readable name.
    pub const fn label(self) -> &'static str {
        match self {
            TabColor::Red => "Red",
            TabColor::Orange => "Orange",
            TabColor::Yellow => "Yellow",
            TabColor::Green => "Green",
            TabColor::Cyan => "Cyan",
            TabColor::Blue => "Blue",
            TabColor::Purple => "Purple",
            TabColor::Pink => "Pink",
        }
    }
}

/// Deserialize a tab colour, mapping unknown values to `None` so that they
/// never invalidate the whole profiles file.
fn lenient_tab_color<'de, D>(deserializer: D) -> Result<Option<TabColor>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Known(TabColor),
        Unknown(serde::de::IgnoredAny),
    }

    Ok(match Option::<Raw>::deserialize(deserializer)? {
        Some(Raw::Known(color)) => Some(color),
        Some(Raw::Unknown(_)) | None => None,
    })
}

/// TLS settings for a profile.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SslConfig {
    #[serde(default)]
    pub mode: SslMode,
    /// Optional PEM file with additional/replacement root certificates for
    /// `verify-ca` / `verify-full`. When absent the platform trust store is used.
    #[serde(default)]
    pub root_cert_path: Option<PathBuf>,
}

/// Which authentication method to use for the SSH jump host.
///
/// Wire format (internally tagged, camelCase):
/// `{ "type": "password" } | { "type": "privateKey", "keyPath": "..." }`.
/// The password or key passphrase is never stored here; it lives in the
/// [`crate::SecretStore`] under the profile's separate SSH secret.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SshAuthMethod {
    /// Password authentication against the SSH server.
    #[default]
    Password,
    /// Public-key authentication using a private key file on disk
    /// (OpenSSH, PEM or PuTTY `.ppk` format), optionally encrypted with a passphrase.
    PrivateKey {
        /// Path to the private key file.
        #[serde(rename = "keyPath")]
        key_path: String,
    },
}

/// SSH tunnel (jump host) settings for a profile.
///
/// Never contains a password or passphrase. Existing `profiles.json` files
/// with `sshTunnel: null` or the older four-field object (without `auth`)
/// still deserialize; a missing `auth` defaults to [`SshAuthMethod::Password`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTunnelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub auth: SshAuthMethod,
}

impl SshTunnelConfig {
    /// Check the tunnel settings when the tunnel is enabled. A disabled
    /// tunnel block is ignored regardless of its other fields.
    pub fn validate(&self) -> Result<(), DbError> {
        if !self.enabled {
            return Ok(());
        }
        if self.host.trim().is_empty() {
            return Err(DbError::Config(
                "SSH host must not be empty when the tunnel is enabled".into(),
            ));
        }
        if self.port == 0 {
            return Err(DbError::Config(
                "SSH port must not be 0 when the tunnel is enabled".into(),
            ));
        }
        if self.username.trim().is_empty() {
            return Err(DbError::Config(
                "SSH username must not be empty when the tunnel is enabled".into(),
            ));
        }
        if let SshAuthMethod::PrivateKey { key_path } = &self.auth
            && key_path.trim().is_empty()
        {
            return Err(DbError::Config(
                "SSH private key path must not be empty when private-key authentication is selected"
                    .into(),
            ));
        }
        Ok(())
    }
}

fn default_ssh_port() -> u16 {
    22
}

impl Default for SshTunnelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: default_ssh_port(),
            username: String::new(),
            auth: SshAuthMethod::Password,
        }
    }
}

const fn default_true() -> bool {
    true
}

const fn default_statement_timeout() -> u64 {
    DEFAULT_STATEMENT_TIMEOUT_MS
}

const fn default_connect_timeout() -> u64 {
    DEFAULT_CONNECT_TIMEOUT_MS
}

/// A saved connection description. Contains no secret material.
///
/// `read_only` defaults to `true` when omitted during deserialization, so a
/// partially specified profile can never silently become writable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfile {
    pub id: Uuid,
    pub name: String,
    /// Optional short label shown on this connection's tabs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_label: Option<String>,
    /// Optional colour of the tab label chip. Unknown values load as `None`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_tab_color"
    )]
    pub tab_color: Option<TabColor>,
    pub kind: DbKind,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    #[serde(default)]
    pub ssl: SslConfig,
    /// Safe by default: writable access must be opted into explicitly.
    #[serde(default = "default_true")]
    pub read_only: bool,
    /// Session `statement_timeout` in milliseconds; `0` disables it.
    #[serde(default = "default_statement_timeout")]
    pub statement_timeout_ms: u64,
    /// Connect timeout in milliseconds; `0` means no explicit timeout.
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_ms: u64,
    #[serde(default)]
    pub ssh_tunnel: Option<SshTunnelConfig>,
}

impl ConnectionProfile {
    /// The access mode implied by `read_only`.
    pub fn access_mode(&self) -> AccessMode {
        if self.read_only {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        }
    }

    /// Check the profile for obviously invalid values before connecting.
    pub fn validate(&self) -> Result<(), DbError> {
        if self.name.trim().is_empty() {
            return Err(DbError::Config("profile name must not be empty".into()));
        }
        if self.host.trim().is_empty() {
            return Err(DbError::Config("host must not be empty".into()));
        }
        // MySQL/MariaDB allows connecting without a default database
        // (`DATABASE()` is NULL) and then browsing schemas/databases.
        if self.database.trim().is_empty() && self.kind != DbKind::MySql {
            return Err(DbError::Config("database must not be empty".into()));
        }
        if self.username.trim().is_empty() {
            return Err(DbError::Config("username must not be empty".into()));
        }
        if self.port == 0 {
            return Err(DbError::Config("port must not be 0".into()));
        }
        if let Some(ssh_tunnel) = &self.ssh_tunnel {
            ssh_tunnel.validate()?;
        }
        Ok(())
    }
}

/// Bounds applied to rows and cells of query results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryLimits {
    pub max_rows: usize,
    pub max_cell_chars: usize,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_MAX_ROWS,
            max_cell_chars: DEFAULT_MAX_CELL_CHARS,
        }
    }
}

impl QueryLimits {
    /// `max_rows` clamped into `1..=HARD_MAX_ROWS`.
    pub fn effective_max_rows(&self) -> usize {
        self.max_rows.clamp(1, HARD_MAX_ROWS)
    }

    /// `max_cell_chars`, at least 1 so truncation stays well-defined.
    pub fn effective_max_cell_chars(&self) -> usize {
        self.max_cell_chars.max(1)
    }

    /// Clamp a requested row cap into `1..=HARD_MAX_ROWS`.
    pub fn clamp_requested_rows(&self, requested: Option<usize>) -> usize {
        match requested {
            Some(n) => n.clamp(1, HARD_MAX_ROWS),
            None => self.effective_max_rows(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> ConnectionProfile {
        ConnectionProfile {
            id: Uuid::new_v4(),
            name: "local".into(),
            tab_label: None,
            tab_color: None,
            kind: DbKind::Postgres,
            host: "localhost".into(),
            port: 5432,
            database: "postgres".into(),
            username: "postgres".into(),
            ssl: SslConfig::default(),
            read_only: true,
            statement_timeout_ms: DEFAULT_STATEMENT_TIMEOUT_MS,
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            ssh_tunnel: None,
        }
    }

    #[test]
    fn tab_label_defaults_to_none_and_round_trips() {
        let json = r#"{
            "id": "00000000-0000-4000-8000-000000000000",
            "name": "local",
            "kind": "postgres",
            "host": "localhost",
            "port": 5432,
            "database": "postgres",
            "username": "postgres"
        }"#;
        let parsed: ConnectionProfile = serde_json::from_str(json).unwrap();
        assert!(parsed.tab_label.is_none());

        let mut labelled = profile();
        labelled.tab_label = Some("PROD".into());
        let value = serde_json::to_value(&labelled).unwrap();
        assert_eq!(value["tabLabel"], "PROD");
        let back: ConnectionProfile = serde_json::from_value(value).unwrap();
        assert_eq!(back.tab_label.as_deref(), Some("PROD"));

        let unlabelled = profile();
        let value = serde_json::to_value(&unlabelled).unwrap();
        assert!(value.get("tabLabel").is_none());
    }

    #[test]
    fn tab_color_defaults_to_none_and_is_omitted() {
        let value = serde_json::to_value(profile()).unwrap();
        assert!(value.get("tabColor").is_none());
        let parsed: ConnectionProfile = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.tab_color, None);
    }

    #[test]
    fn tab_color_values_round_trip_as_their_id() {
        for color in TabColor::ALL {
            let mut colored = profile();
            colored.tab_color = Some(color);
            let value = serde_json::to_value(&colored).unwrap();
            assert_eq!(value["tabColor"], color.id());
            let back: ConnectionProfile = serde_json::from_value(value).unwrap();
            assert_eq!(back.tab_color, Some(color));
        }
    }

    #[test]
    fn unknown_tab_color_loads_as_none() {
        for raw in [r#""teal""#, r##""#ff0000""##, "null", "7", "{}"] {
            let mut value = serde_json::to_value(profile()).unwrap();
            value["tabColor"] = serde_json::from_str(raw).unwrap();
            let json = serde_json::to_string(&value).unwrap();
            let parsed: ConnectionProfile = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.tab_color, None, "{raw}");
        }
    }

    #[test]
    fn read_only_defaults_to_true_from_minimal_json() {
        let json = r#"{
            "id": "00000000-0000-4000-8000-000000000000",
            "name": "local",
            "kind": "postgres",
            "host": "localhost",
            "port": 5432,
            "database": "postgres",
            "username": "postgres"
        }"#;
        let parsed: ConnectionProfile = serde_json::from_str(json).unwrap();
        assert!(parsed.read_only);
        assert_eq!(parsed.access_mode(), AccessMode::ReadOnly);
        assert_eq!(parsed.statement_timeout_ms, DEFAULT_STATEMENT_TIMEOUT_MS);
        assert_eq!(parsed.connect_timeout_ms, DEFAULT_CONNECT_TIMEOUT_MS);
        assert_eq!(parsed.ssl.mode, SslMode::Prefer);
        assert!(parsed.ssl.root_cert_path.is_none());
        assert!(parsed.ssh_tunnel.is_none());
    }

    #[test]
    fn access_mode_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&AccessMode::ReadOnly).unwrap(),
            "\"read_only\""
        );
        assert_eq!(
            serde_json::to_string(&AccessMode::ReadWrite).unwrap(),
            "\"read_write\""
        );
    }

    #[test]
    fn ssl_mode_serializes_kebab_case() {
        let cases = [
            (SslMode::Disable, "\"disable\""),
            (SslMode::Prefer, "\"prefer\""),
            (SslMode::Require, "\"require\""),
            (SslMode::VerifyCa, "\"verify-ca\""),
            (SslMode::VerifyFull, "\"verify-full\""),
        ];
        for (mode, expected) in cases {
            assert_eq!(serde_json::to_string(&mode).unwrap(), expected);
            let back: SslMode = serde_json::from_str(expected).unwrap();
            assert_eq!(back, mode);
        }
        assert_eq!(SslMode::default(), SslMode::Prefer);
    }

    #[test]
    fn profile_json_never_contains_password() {
        let json = serde_json::to_string(&profile()).unwrap();
        assert!(!json.contains("password"));
    }

    #[test]
    fn validate_rejects_missing_fields() {
        assert!(profile().validate().is_ok());

        let mut p = profile();
        p.name = "  ".into();
        assert!(matches!(p.validate(), Err(DbError::Config(_))));

        let mut p = profile();
        p.host = String::new();
        assert!(matches!(p.validate(), Err(DbError::Config(_))));

        let mut p = profile();
        p.database = String::new();
        assert!(matches!(p.validate(), Err(DbError::Config(_))));

        // MySQL/MariaDB may connect without a default database.
        let mut p = profile();
        p.kind = DbKind::MySql;
        p.port = 3306;
        p.database = String::new();
        assert!(p.validate().is_ok());

        let mut p = profile();
        p.username = String::new();
        assert!(matches!(p.validate(), Err(DbError::Config(_))));

        let mut p = profile();
        p.port = 0;
        assert!(matches!(p.validate(), Err(DbError::Config(_))));
    }

    #[test]
    fn legacy_ssh_tunnel_shape_deserializes_with_password_auth() {
        let json = r#"{
            "id": "00000000-0000-4000-8000-000000000000",
            "name": "local",
            "kind": "postgres",
            "host": "localhost",
            "port": 5432,
            "database": "postgres",
            "username": "postgres",
            "sshTunnel": {
                "enabled": true,
                "host": "jump.example",
                "port": 2222,
                "username": "jump"
            }
        }"#;
        let parsed: ConnectionProfile = serde_json::from_str(json).unwrap();
        let tunnel = parsed.ssh_tunnel.as_ref().expect("tunnel block");
        assert!(tunnel.enabled);
        assert_eq!(tunnel.host, "jump.example");
        assert_eq!(tunnel.port, 2222);
        assert_eq!(tunnel.username, "jump");
        assert_eq!(tunnel.auth, SshAuthMethod::Password);
        assert!(parsed.validate().is_ok());

        let with_null: ConnectionProfile = serde_json::from_str(&json.replace(
            r#""sshTunnel": {
                "enabled": true,
                "host": "jump.example",
                "port": 2222,
                "username": "jump"
            }"#,
            r#""sshTunnel": null"#,
        ))
        .unwrap();
        assert!(with_null.ssh_tunnel.is_none());
    }

    #[test]
    fn ssh_auth_serializes_internally_tagged_camel_case() {
        let password = serde_json::to_value(SshAuthMethod::Password).unwrap();
        assert_eq!(password, serde_json::json!({ "type": "password" }));

        let key = SshAuthMethod::PrivateKey {
            key_path: "C:/keys/id_ed25519".into(),
        };
        let json = serde_json::to_value(&key).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "privateKey",
                "keyPath": "C:/keys/id_ed25519"
            })
        );
        let back: SshAuthMethod = serde_json::from_value(json).unwrap();
        assert_eq!(back, key);

        let tunnel = SshTunnelConfig {
            enabled: true,
            host: "jump.example".into(),
            port: 22,
            username: "jump".into(),
            auth: key,
        };
        let serialized = serde_json::to_string(&tunnel).unwrap();
        assert!(!serialized.contains("password"));
        assert!(!serialized.contains("passphrase"));
    }

    #[test]
    fn ssh_tunnel_validation_only_applies_when_enabled() {
        let disabled = SshTunnelConfig {
            enabled: false,
            host: String::new(),
            port: 0,
            username: String::new(),
            auth: SshAuthMethod::PrivateKey {
                key_path: String::new(),
            },
        };
        assert!(disabled.validate().is_ok());

        let base = SshTunnelConfig {
            enabled: true,
            host: "jump.example".into(),
            port: 22,
            username: "jump".into(),
            auth: SshAuthMethod::Password,
        };
        assert!(base.validate().is_ok());

        let mut bad = base.clone();
        bad.host = "  ".into();
        assert!(matches!(bad.validate(), Err(DbError::Config(_))));

        let mut bad = base.clone();
        bad.port = 0;
        assert!(matches!(bad.validate(), Err(DbError::Config(_))));

        let mut bad = base.clone();
        bad.username = String::new();
        assert!(matches!(bad.validate(), Err(DbError::Config(_))));

        let mut bad = base;
        bad.auth = SshAuthMethod::PrivateKey {
            key_path: " ".into(),
        };
        assert!(matches!(bad.validate(), Err(DbError::Config(_))));

        let mut profile = profile();
        profile.ssh_tunnel = Some(SshTunnelConfig {
            enabled: true,
            host: String::new(),
            port: 22,
            username: "jump".into(),
            auth: SshAuthMethod::Password,
        });
        assert!(matches!(profile.validate(), Err(DbError::Config(_))));
    }

    #[test]
    fn limits_clamp() {
        let limits = QueryLimits::default();
        assert_eq!(limits.effective_max_rows(), 500);
        assert_eq!(limits.effective_max_cell_chars(), 10_000);

        let small = QueryLimits {
            max_rows: 0,
            max_cell_chars: 0,
        };
        assert_eq!(small.effective_max_rows(), 1);
        assert_eq!(small.effective_max_cell_chars(), 1);

        let huge = QueryLimits {
            max_rows: usize::MAX,
            max_cell_chars: 5,
        };
        assert_eq!(huge.effective_max_rows(), HARD_MAX_ROWS);

        assert_eq!(limits.clamp_requested_rows(None), 500);
        assert_eq!(limits.clamp_requested_rows(Some(0)), 1);
        assert_eq!(limits.clamp_requested_rows(Some(usize::MAX)), HARD_MAX_ROWS);
        assert_eq!(limits.clamp_requested_rows(Some(10)), 10);
    }
}
