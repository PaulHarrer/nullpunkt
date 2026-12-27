//! Error type returned by every UI command.
//!
//! It serializes to the exact same flat JSON shape as [`db_core::DbErrorDto`]
//! (`kind`, `message`, optional `code`/`detail`/`hint`/`position`, `dangers`),
//! with two extra kinds that only exist at the UI boundary:
//! `sessionNotFound` and `profileNotFound`.
//!
//! No message contains a password or secret value.

use db_core::{DbError, DbErrorDto};
use serde::{Serialize, Serializer};

/// Error returned from all UI commands.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// Any error coming from the database core (driver, guard, I/O, ...).
    #[error(transparent)]
    Db(#[from] DbError),

    /// The given session id is not an open session.
    #[error("session not found")]
    SessionNotFound,

    /// The given profile id does not exist in the profile store.
    #[error("profile not found")]
    ProfileNotFound,
}

impl CommandError {
    /// Stable machine-readable kind name sent to the frontend.
    pub fn kind_str(&self) -> &'static str {
        match self {
            CommandError::Db(err) => err.kind_str(),
            CommandError::SessionNotFound => "sessionNotFound",
            CommandError::ProfileNotFound => "profileNotFound",
        }
    }

    /// Flat DTO rendered at the UI boundary.
    pub fn to_dto(&self) -> DbErrorDto {
        match self {
            CommandError::Db(err) => err.to_dto(),
            CommandError::SessionNotFound | CommandError::ProfileNotFound => DbErrorDto {
                kind: self.kind_str().to_string(),
                message: self.to_string(),
                code: None,
                detail: None,
                hint: None,
                position: None,
                dangers: Vec::new(),
            },
        }
    }
}

impl From<CommandError> for DbErrorDto {
    fn from(error: CommandError) -> Self {
        error.to_dto()
    }
}

impl Serialize for CommandError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.to_dto().serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::DbKind;

    #[test]
    fn db_errors_keep_their_dto_shape() {
        let err = CommandError::from(DbError::Unsupported(format!(
            "no driver registered for {}",
            DbKind::MySql.badge()
        )));
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "unsupported");
        assert!(json["message"].as_str().unwrap().contains("MY"));
        assert!(json["code"].is_null());
        assert!(json["detail"].is_null());
        assert!(json["hint"].is_null());
        assert!(json["position"].is_null());
        assert_eq!(json["dangers"], serde_json::json!([]));
    }

    #[test]
    fn flat_dto_kinds_serialize_flat() {
        let err = CommandError::SessionNotFound;
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "sessionNotFound");
        assert_eq!(json["message"], "session not found");
        assert_eq!(err.kind_str(), "sessionNotFound");

        let err = CommandError::ProfileNotFound;
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["kind"], "profileNotFound");
        assert_eq!(json["message"], "profile not found");
    }
}
