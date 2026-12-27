//! Registry mapping [`DbKind`] to a driver implementation.

use std::collections::HashMap;
use std::sync::Arc;

use crate::driver::DatabaseDriver;
use crate::error::DbError;
use crate::kind::DbKind;

/// Holds the compiled-in drivers, keyed by database kind.
#[derive(Default)]
pub struct DriverRegistry {
    drivers: HashMap<DbKind, Arc<dyn DatabaseDriver>>,
}

impl DriverRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry with every driver enabled by the active feature set.
    ///
    /// The drivers use an in-memory known-hosts store; production callers
    /// that need TOFU persistence should use
    /// [`DriverRegistry::with_known_hosts`] instead.
    pub fn with_defaults() -> Self {
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        {
            let known_hosts = Arc::new(crate::ssh::KnownHostsStore::in_memory());
            Self::with_known_hosts(known_hosts)
        }
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        {
            Self::new()
        }
    }

    /// Registry with every driver enabled by the active feature set, using
    /// `known_hosts` for SSH jump-host key verification.
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    pub fn with_known_hosts(known_hosts: Arc<crate::ssh::KnownHostsStore>) -> Self {
        let mut registry = Self::new();
        #[cfg(feature = "postgres")]
        registry.register(Arc::new(crate::postgres::PgDriver::new(Arc::clone(
            &known_hosts,
        ))));
        #[cfg(feature = "mysql")]
        registry.register(Arc::new(crate::mysql::MySqlDriver::new(Arc::clone(
            &known_hosts,
        ))));
        registry
    }

    /// Register a driver under its own `kind()`, replacing any previous one.
    pub fn register(&mut self, driver: Arc<dyn DatabaseDriver>) {
        self.drivers.insert(driver.kind(), driver);
    }

    /// Look up the driver for `kind`.
    pub fn get(&self, kind: DbKind) -> Result<Arc<dyn DatabaseDriver>, DbError> {
        self.drivers.get(&kind).cloned().ok_or_else(|| {
            DbError::Unsupported(format!(
                "no driver registered for {} (feature not enabled or not implemented)",
                kind.label()
            ))
        })
    }

    /// Kinds that currently have a registered driver, in `DbKind::ALL` order.
    pub fn available_kinds(&self) -> Vec<DbKind> {
        DbKind::ALL
            .iter()
            .copied()
            .filter(|k| self.drivers.contains_key(k))
            .collect()
    }

    /// Whether a driver for `kind` is registered.
    pub fn contains(&self, kind: DbKind) -> bool {
        self.drivers.contains_key(&kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_matches_feature_set() {
        let registry = DriverRegistry::with_defaults();
        #[cfg(all(feature = "postgres", feature = "mysql"))]
        let expected = vec![DbKind::Postgres, DbKind::MySql];
        #[cfg(all(feature = "postgres", not(feature = "mysql")))]
        let expected = vec![DbKind::Postgres];
        #[cfg(all(not(feature = "postgres"), feature = "mysql"))]
        let expected = vec![DbKind::MySql];
        #[cfg(not(any(feature = "postgres", feature = "mysql")))]
        let expected: Vec<DbKind> = Vec::new();
        assert_eq!(registry.available_kinds(), expected);

        #[cfg(feature = "postgres")]
        {
            assert!(registry.contains(DbKind::Postgres));
            let driver = registry.get(DbKind::Postgres).unwrap();
            assert_eq!(driver.kind(), DbKind::Postgres);
        }
        #[cfg(not(feature = "postgres"))]
        {
            assert!(!registry.contains(DbKind::Postgres));
            assert!(matches!(
                registry.get(DbKind::Postgres),
                Err(DbError::Unsupported(_))
            ));
        }

        #[cfg(feature = "mysql")]
        {
            assert!(registry.contains(DbKind::MySql));
            let driver = registry.get(DbKind::MySql).unwrap();
            assert_eq!(driver.kind(), DbKind::MySql);
        }
        #[cfg(not(feature = "mysql"))]
        {
            assert!(!registry.contains(DbKind::MySql));
            assert!(matches!(
                registry.get(DbKind::MySql),
                Err(DbError::Unsupported(_))
            ));
        }

        // SQLite and SQL Server remain placeholder kinds without a driver.
        for kind in [DbKind::Sqlite, DbKind::Mssql] {
            assert!(!registry.contains(kind));
            assert!(matches!(registry.get(kind), Err(DbError::Unsupported(_))));
        }
    }

    #[test]
    fn empty_registry_reports_unsupported() {
        let registry = DriverRegistry::new();
        assert!(registry.available_kinds().is_empty());
        assert!(matches!(
            registry.get(DbKind::Postgres),
            Err(DbError::Unsupported(_))
        ));
        assert!(matches!(
            registry.get(DbKind::MySql),
            Err(DbError::Unsupported(_))
        ));
    }
}
