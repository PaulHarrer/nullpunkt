//! End-to-end MySQL/MariaDB seed test.
//!
//! Uses the same environment variables as `crates/db-core/tests/mysql_it.rs`:
//!
//! | Variable                     | Default     |
//! |------------------------------|-------------|
//! | `NULLPUNKT_TEST_MY_HOST`     | `localhost` |
//! | `NULLPUNKT_TEST_MY_PORT`     | `3306`      |
//! | `NULLPUNKT_TEST_MY_USER`     | `root`      |
//! | `NULLPUNKT_TEST_MY_PASSWORD` | (required)  |
//! | `NULLPUNKT_TEST_MY_SSLMODE`  | `prefer`    |
//!
//! Without `NULLPUNKT_TEST_MY_PASSWORD` the test prints a skipping line and
//! passes. It seeds through saved MySQL profiles whose configured default
//! database is empty (and another whose configured database does not exist),
//! into throw-away databases that are not created before the seed, for both
//! `drop = false` and `drop = true`, and drops them afterwards.

#![forbid(unsafe_code)]

use std::sync::Arc;

use app_core::debug_seed::{SeedOptions, seed_test_data};
use app_core::dto::PasswordUpdate;
use app_core::mcp::McpState;
use app_core::profiles::ProfileStore;
use app_core::service::{profile_save, sessions_list};
use app_core::state::AppState;
use db_core::{
    ConnectCredentials, ConnectionProfile, DbKind, DbSession, DriverRegistry, KnownHostsStore,
    MemorySecretStore, QueryLimits, QueryRequest, SecretStore, SslConfig, SslMode, StatementResult,
    TableKind,
};
use secrecy::{ExposeSecret, SecretString};
use tempfile::TempDir;
use uuid::Uuid;

fn env_var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn ssl_mode() -> SslMode {
    match env_var("NULLPUNKT_TEST_MY_SSLMODE", "prefer").as_str() {
        "disable" => SslMode::Disable,
        "prefer" => SslMode::Prefer,
        "require" => SslMode::Require,
        "verify-ca" => SslMode::VerifyCa,
        "verify-full" => SslMode::VerifyFull,
        other => panic!("unsupported NULLPUNKT_TEST_MY_SSLMODE value: {other}"),
    }
}

fn profile(database: &str) -> ConnectionProfile {
    ConnectionProfile {
        id: Uuid::new_v4(),
        name: "seed-it".into(),
        kind: DbKind::MySql,
        host: env_var("NULLPUNKT_TEST_MY_HOST", "localhost"),
        port: env_var("NULLPUNKT_TEST_MY_PORT", "3306")
            .parse()
            .expect("NULLPUNKT_TEST_MY_PORT must be a number"),
        database: database.into(),
        username: env_var("NULLPUNKT_TEST_MY_USER", "root"),
        ssl: SslConfig {
            mode: ssl_mode(),
            root_cert_path: None,
        },
        read_only: false,
        statement_timeout_ms: 30_000,
        connect_timeout_ms: 10_000,
        tab_label: None,
        tab_color: None,
        ssh_tunnel: None,
    }
}

fn expected_counts(rows: u32) -> Vec<(String, i64)> {
    // Each order gets 2 items for even ids and 3 for odd ids.
    let order_items = i64::from(rows) * 2 + i64::from(rows.div_ceil(2));
    vec![
        ("customers".to_string(), i64::from((rows / 10).max(1))),
        ("products".to_string(), 200),
        ("orders".to_string(), i64::from(rows)),
        ("order_items".to_string(), order_items),
        ("all_types".to_string(), 50),
        (
            "order_summary (view)".to_string(),
            i64::from((rows / 10).max(1)),
        ),
    ]
}

async fn schema_exists(session: &Arc<dyn DbSession>, schema: &str) -> bool {
    session
        .list_schemas(true)
        .await
        .expect("list_schemas failed")
        .iter()
        .any(|found| found.name == schema)
}

async fn assert_seeded_relations(session: &Arc<dyn DbSession>, schema: &str) {
    let tables = session
        .list_tables(schema)
        .await
        .expect("list_tables failed for seeded schema");
    let mut names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "all_types",
            "customers",
            "order_items",
            "order_summary",
            "orders",
            "products"
        ],
        "seeded schema must list its 5 tables and 1 view"
    );
    let table_names = tables
        .iter()
        .filter(|table| table.kind == TableKind::Table)
        .count();
    let view_names = tables
        .iter()
        .filter(|table| table.kind == TableKind::View)
        .count();
    assert_eq!(table_names, 5, "seeded schema must have 5 tables");
    assert_eq!(view_names, 1, "seeded schema must have 1 view");
}

async fn assert_null_row(session: &Arc<dyn DbSession>, schema: &str) {
    // The row generated for g = 50 is the only one with NULL in every nullable
    // column; its AUTO_INCREMENT id depends on the derived table's row order.
    let nullable = [
        "tinyint_val",
        "text_val",
        "binary_val",
        "timestamp_val",
        "uuid_val",
        "enum_val",
        "json_val",
        "point_val",
    ];
    let filter = nullable
        .iter()
        .map(|column| format!("{column} IS NULL"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let outcome = session
        .execute_query(
            &QueryRequest {
                sql: format!(
                    "SELECT id, {} FROM {schema}.all_types WHERE {filter}",
                    nullable.join(", ")
                ),
                confirmed_dangerous: false,
                max_rows: None,
            },
            &QueryLimits::default(),
        )
        .await
        .expect("all_types null row query failed");
    let StatementResult::Rows { result, .. } = &outcome.results[0] else {
        panic!("all_types null row query did not return rows");
    };
    assert_eq!(result.rows.len(), 1, "exactly one all-NULL row expected");
    let row = &result.rows[0];
    assert!(row.first().and_then(|cell| cell.as_deref()).is_some());
    for (index, cell) in row.iter().enumerate().skip(1) {
        assert!(
            cell.is_none(),
            "column {index} of the all-NULL row must be NULL"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seed_test_data_mysql_seeds_new_databases_for_drop_modes() {
    let Ok(password) = std::env::var("NULLPUNKT_TEST_MY_PASSWORD") else {
        println!("skipping: NULLPUNKT_TEST_MY_PASSWORD not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let registry = DriverRegistry::with_defaults();
    let profiles = ProfileStore::load(dir.path().join("profiles.json")).unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let known_hosts = Arc::new(KnownHostsStore::in_memory());
    let state = AppState::with_parts(
        registry,
        profiles,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        known_hosts,
    )
    .unwrap();
    let mcp = McpState::new(dir.path()).unwrap();

    // A profile with no configured default database.
    let saved = profile_save(
        &state,
        &mcp,
        profile(""),
        PasswordUpdate::Set {
            value: password.clone(),
        },
        PasswordUpdate::Keep,
    )
    .await
    .expect("save profile");

    let secret = SecretString::from(password);
    let driver = state
        .registry
        .get(DbKind::MySql)
        .expect("mysql driver must be registered");
    let inspect = driver
        .connect(&saved, ConnectCredentials::password_only(Some(&secret)))
        .await
        .expect("inspect connect failed");

    for drop in [false, true] {
        let schema = format!("np_seed_{}", &Uuid::new_v4().simple().to_string()[..8]);
        assert!(
            !schema_exists(&inspect, &schema).await,
            "throw-away database {schema} must not exist before seeding"
        );
        let options = SeedOptions {
            schema: schema.clone(),
            rows: 37,
            drop,
        };
        for pass in 0..2 {
            let result = seed_test_data(&state, saved.id, options.clone())
                .await
                .unwrap_or_else(|err| panic!("seed drop={drop} pass={pass} failed: {err:?}"));
            assert_eq!(result.schema, schema);
            assert_eq!(result.counts, expected_counts(37));
            assert!(
                sessions_list(&state).await.is_empty(),
                "seeding must use a dedicated session, not a UI session"
            );
            assert!(
                schema_exists(&inspect, &schema).await,
                "database {schema} must exist after seeding"
            );
        }
        assert_seeded_relations(&inspect, &schema).await;
        assert_null_row(&inspect, &schema).await;
        inspect
            .execute_script(&format!("DROP DATABASE IF EXISTS {schema};"))
            .await
            .expect("cleanup failed");
        assert!(!schema_exists(&inspect, &schema).await);
    }
    let _ = inspect.disconnect().await;

    // A profile whose configured default database does not exist on the
    // server yet must still seed: the seed session clears it before connect
    // and the script creates/selects the target database with USE.
    let missing = format!("np_missing_{}", &Uuid::new_v4().simple().to_string()[..8]);
    let saved_missing = profile_save(
        &state,
        &mcp,
        profile(&missing),
        PasswordUpdate::Set {
            value: secret.expose_secret().to_string(),
        },
        PasswordUpdate::Keep,
    )
    .await
    .expect("save profile with missing default database");
    let schema = format!("np_seed_{}", &Uuid::new_v4().simple().to_string()[..8]);
    let result = seed_test_data(
        &state,
        saved_missing.id,
        SeedOptions {
            schema: schema.clone(),
            rows: 37,
            drop: false,
        },
    )
    .await
    .expect("seed through a profile with a missing default database failed");
    assert_eq!(result.counts, expected_counts(37));

    let cleanup = driver
        .connect(&saved, ConnectCredentials::password_only(Some(&secret)))
        .await
        .expect("cleanup connect failed");
    cleanup
        .execute_script(&format!("DROP DATABASE IF EXISTS {schema};"))
        .await
        .expect("cleanup failed");
    let _ = cleanup.disconnect().await;
}
