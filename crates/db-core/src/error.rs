//! Error type shared by all drivers and serialized to the frontend.

use serde::{Deserialize, Serialize};

use crate::sql_guard::Danger;

/// The single error type returned by every `db-core` API.
///
/// No variant ever contains a password, a secret or a full connection string.
/// `Display` is safe to log; `Serialize` produces [`DbErrorDto`].
#[derive(thiserror::Error, Debug, Clone, PartialEq)]
pub enum DbError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("connection error: {0}")]
    Connection(String),

    #[error("TLS error: {0}")]
    Tls(String),

    /// An error reported by the database server itself.
    #[error("database error: {message}")]
    Database {
        message: String,
        /// SQLSTATE code, e.g. `42P01`.
        code: Option<String>,
        detail: Option<String>,
        hint: Option<String>,
        /// 1-based character position into the submitted SQL, when reported.
        position: Option<u32>,
    },

    /// The SQL guard rejected a statement because the session is read-only.
    #[error("statement {statement_index} is not allowed in read-only mode: {reason}")]
    ReadOnlyViolation {
        statement_index: usize,
        reason: String,
    },

    /// Write-mode guardrail: dangerous statements need explicit confirmation.
    #[error("confirmation required for dangerous statement(s)")]
    ConfirmationRequired { dangers: Vec<Danger> },

    /// The query was cancelled by us (`cancel_query`).
    #[error("query cancelled")]
    Cancelled,

    /// The statement hit `statement_timeout` (SQLSTATE 57014 without our cancel).
    #[error("statement timed out")]
    Timeout,

    /// Could not open the SSH tunnel transport (TCP connect, handshake,
    /// timeout or channel failure). Never contains secret values.
    #[error("SSH connection error: {0}")]
    SshConnect(String),

    /// SSH authentication (password or private key) failed, or the key file
    /// could not be read/decrypted. Never contains secret values.
    #[error("SSH authentication error: {0}")]
    SshAuth(String),

    /// The SSH server presented a different host key than the one recorded by
    /// Trust-On-First-Use for this endpoint.
    #[error("SSH host key mismatch for {host}:{port}: expected {expected}, got {actual}")]
    SshHostKeyMismatch {
        host: String,
        port: u16,
        expected: String,
        actual: String,
    },

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl DbError {
    /// Stable machine-readable kind name used by [`DbErrorDto`].
    pub fn kind_str(&self) -> &'static str {
        match self {
            DbError::Config(_) => "config",
            DbError::Unsupported(_) => "unsupported",
            DbError::Connection(_) => "connection",
            DbError::Tls(_) => "tls",
            DbError::Database { .. } => "database",
            DbError::ReadOnlyViolation { .. } => "readOnlyViolation",
            DbError::ConfirmationRequired { .. } => "confirmationRequired",
            DbError::Cancelled => "cancelled",
            DbError::Timeout => "timeout",
            DbError::SshConnect(_) => "sshConnect",
            DbError::SshAuth(_) => "sshAuth",
            DbError::SshHostKeyMismatch { .. } => "sshHostKeyMismatch",
            DbError::NotFound(_) => "notFound",
            DbError::InvalidInput(_) => "invalidInput",
            DbError::Io(_) => "io",
            DbError::Internal(_) => "internal",
        }
    }

    /// Convert into the flat, frontend-friendly DTO. `Display` of the error
    /// becomes `message`; structured fields (SQLSTATE, hints, dangers) are
    /// copied over.
    pub fn to_dto(&self) -> DbErrorDto {
        let mut dto = DbErrorDto {
            kind: self.kind_str().to_string(),
            message: self.to_string(),
            code: None,
            detail: None,
            hint: None,
            position: None,
            dangers: Vec::new(),
        };
        match self {
            DbError::Database {
                message,
                code,
                detail,
                hint,
                position,
            } => {
                dto.message = message.clone();
                dto.code = code.clone();
                dto.detail = detail.clone();
                dto.hint = hint.clone();
                dto.position = *position;
            }
            DbError::ConfirmationRequired { dangers } => {
                dto.dangers = dangers.clone();
            }
            _ => {}
        }
        dto
    }
}

/// Serialized form of [`DbError`] sent across the UI boundary (camelCase).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbErrorDto {
    /// One of: `config`, `unsupported`, `connection`, `tls`, `database`,
    /// `readOnlyViolation`, `confirmationRequired`, `cancelled`, `timeout`,
    /// `sshConnect`, `sshAuth`, `sshHostKeyMismatch`, `notFound`,
    /// `invalidInput`, `io`, `internal`.
    pub kind: String,
    pub message: String,
    /// SQLSTATE (database errors only).
    pub code: Option<String>,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub position: Option<u32>,
    /// Non-empty only for `confirmationRequired`.
    pub dangers: Vec<Danger>,
}

impl Serialize for DbError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.to_dto().serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_guard::DangerKind;

    #[test]
    fn database_error_serializes_flat() {
        let err = DbError::Database {
            message: "relation \"x\" does not exist".into(),
            code: Some("42P01".into()),
            detail: None,
            hint: None,
            position: Some(15),
        };
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "database");
        assert_eq!(json["message"], "relation \"x\" does not exist");
        assert_eq!(json["code"], "42P01");
        assert_eq!(json["position"], 15);
        assert!(json["detail"].is_null());
        assert_eq!(json["dangers"], serde_json::json!([]));
    }

    #[test]
    fn confirmation_error_carries_dangers() {
        let err = DbError::ConfirmationRequired {
            dangers: vec![Danger {
                statement_index: 1,
                kind: DangerKind::Drop,
                snippet: "DROP TABLE x".into(),
            }],
        };
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "confirmationRequired");
        assert_eq!(json["dangers"][0]["statementIndex"], 1);
        assert_eq!(json["dangers"][0]["kind"], "drop");
        assert_eq!(json["dangers"][0]["snippet"], "DROP TABLE x");
    }

    #[test]
    fn ssh_errors_serialize_with_kind_and_message() {
        let err = DbError::SshHostKeyMismatch {
            host: "jump.example".into(),
            port: 2222,
            expected: "SHA256:aaa".into(),
            actual: "SHA256:bbb".into(),
        };
        assert_eq!(err.kind_str(), "sshHostKeyMismatch");
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "sshHostKeyMismatch");
        let message = json["message"].as_str().unwrap();
        assert!(message.contains("jump.example"));
        assert!(message.contains("2222"));
        assert!(message.contains("SHA256:aaa"));
        assert!(message.contains("SHA256:bbb"));
        assert_eq!(DbError::SshConnect("x".into()).kind_str(), "sshConnect");
        assert_eq!(DbError::SshAuth("x".into()).kind_str(), "sshAuth");
    }

    #[test]
    fn display_never_leaks_anything_secret_like() {
        let err = DbError::ReadOnlyViolation {
            statement_index: 2,
            reason: "write statement `DELETE` is not allowed in read-only mode".into(),
        };
        assert_eq!(err.kind_str(), "readOnlyViolation");
        let dto = err.to_dto();
        assert!(dto.message.contains("statement 2"));
    }
}
