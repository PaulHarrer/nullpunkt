//! Database engine kinds supported (or planned) by Nullpunkt.

use serde::{Deserialize, Serialize};

/// The database engine a connection profile targets.
///
/// Serialized as lowercase (`"postgres"`, `"mysql"`, `"sqlite"`, `"mssql"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DbKind {
    Postgres,
    MySql,
    Sqlite,
    Mssql,
}

impl DbKind {
    /// All known kinds in a stable presentation order.
    pub const ALL: [DbKind; 4] = [
        DbKind::Postgres,
        DbKind::MySql,
        DbKind::Sqlite,
        DbKind::Mssql,
    ];

    /// Whether the compiled feature set includes a driver for this kind.
    ///
    /// Note: `sqlite` and `mssql` are reserved placeholder features without a
    /// driver implementation yet. Prefer [`crate::DriverRegistry::available_kinds`]
    /// when the question is "is a driver actually registered".
    pub const fn is_available(self) -> bool {
        match self {
            DbKind::Postgres => cfg!(feature = "postgres"),
            DbKind::MySql => cfg!(feature = "mysql"),
            DbKind::Sqlite => cfg!(feature = "sqlite"),
            DbKind::Mssql => cfg!(feature = "mssql"),
        }
    }

    /// Short two-letter badge shown in the UI.
    pub const fn badge(self) -> &'static str {
        match self {
            DbKind::Postgres => "PG",
            DbKind::MySql => "MY",
            DbKind::Sqlite => "SQ",
            DbKind::Mssql => "MS",
        }
    }

    /// Full human-readable engine name for use in sentences.
    pub const fn label(self) -> &'static str {
        match self {
            DbKind::Postgres => "PostgreSQL",
            DbKind::MySql => "MySQL",
            DbKind::Sqlite => "SQLite",
            DbKind::Mssql => "SQL Server",
        }
    }

    /// Conventional default TCP port (None for file-based engines).
    pub const fn default_port(self) -> Option<u16> {
        match self {
            DbKind::Postgres => Some(5432),
            DbKind::MySql => Some(3306),
            DbKind::Sqlite => None,
            DbKind::Mssql => Some(1433),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badges_and_ports() {
        assert_eq!(DbKind::Postgres.badge(), "PG");
        assert_eq!(DbKind::MySql.badge(), "MY");
        assert_eq!(DbKind::Sqlite.badge(), "SQ");
        assert_eq!(DbKind::Mssql.badge(), "MS");
        assert_eq!(DbKind::Postgres.default_port(), Some(5432));
        assert_eq!(DbKind::Sqlite.default_port(), None);
    }

    #[test]
    fn label_is_full_name() {
        assert_eq!(DbKind::Postgres.label(), "PostgreSQL");
        assert_eq!(DbKind::MySql.label(), "MySQL");
        assert_eq!(DbKind::Sqlite.label(), "SQLite");
        assert_eq!(DbKind::Mssql.label(), "SQL Server");
    }

    #[test]
    fn serde_is_lowercase() {
        let json = serde_json::to_string(&DbKind::Postgres).unwrap();
        assert_eq!(json, "\"postgres\"");
        let back: DbKind = serde_json::from_str("\"mssql\"").unwrap();
        assert_eq!(back, DbKind::Mssql);
    }

    #[test]
    fn availability_follows_feature_flags() {
        assert_eq!(DbKind::Postgres.is_available(), cfg!(feature = "postgres"));
        assert_eq!(DbKind::MySql.is_available(), cfg!(feature = "mysql"));
    }
}
