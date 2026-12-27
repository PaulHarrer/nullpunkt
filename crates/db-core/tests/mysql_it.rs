//! MySQL/MariaDB integration tests.
//!
//! Configuration comes from environment variables:
//!
//! | Variable                        | Default     |
//! |---------------------------------|-------------|
//! | `NULLPUNKT_TEST_MY_HOST`        | `localhost` |
//! | `NULLPUNKT_TEST_MY_PORT`        | `3306`      |
//! | `NULLPUNKT_TEST_MY_DB`          | (empty)     |
//! | `NULLPUNKT_TEST_MY_USER`        | `root`      |
//! | `NULLPUNKT_TEST_MY_PASSWORD`    | (required)  |
//! | `NULLPUNKT_TEST_MY_SSLMODE`     | `prefer`    |
//!
//! Without `NULLPUNKT_TEST_MY_PASSWORD` every test prints
//! `skipping: NULLPUNKT_TEST_MY_PASSWORD not set` and passes.
//!
//! Each test works in its own throw-away database `np_test_<8 hex chars>` that
//! is dropped afterwards — also when an assertion panics.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use db_core::{
    AccessMode, ColumnSource, ConnectCredentials, ConnectionProfile, DangerKind, DbError, DbKind,
    DbSession, DriverRegistry, ExportFormat, KnownHostsStore, QueryLimits, QueryRequest, ResultSet,
    RowsRequest, SortDirection, SortSpec, SqlDialect, SshAuthMethod, SshTunnelConfig, SslConfig,
    SslMode, StatementResult, TableKind, TableRef, editor_rows_sql,
};
use futures_util::FutureExt;
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, OptsBuilder, SslOpts};
use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct TestEnv {
    host: String,
    port: u16,
    database: String,
    user: String,
    password: SecretString,
    ssl_mode: SslMode,
}

fn env_var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn test_env() -> Option<TestEnv> {
    let Ok(password) = std::env::var("NULLPUNKT_TEST_MY_PASSWORD") else {
        println!("skipping: NULLPUNKT_TEST_MY_PASSWORD not set");
        return None;
    };
    let ssl_mode = match env_var("NULLPUNKT_TEST_MY_SSLMODE", "prefer").as_str() {
        "disable" => SslMode::Disable,
        "prefer" => SslMode::Prefer,
        "require" => SslMode::Require,
        "verify-ca" => SslMode::VerifyCa,
        "verify-full" => SslMode::VerifyFull,
        other => panic!("unsupported NULLPUNKT_TEST_MY_SSLMODE value: {other}"),
    };
    Some(TestEnv {
        host: env_var("NULLPUNKT_TEST_MY_HOST", "localhost"),
        port: env_var("NULLPUNKT_TEST_MY_PORT", "3306")
            .parse()
            .expect("NULLPUNKT_TEST_MY_PORT must be a number"),
        database: env_var("NULLPUNKT_TEST_MY_DB", ""),
        user: env_var("NULLPUNKT_TEST_MY_USER", "root"),
        password: SecretString::from(password),
        ssl_mode,
    })
}

fn make_profile(env: &TestEnv, read_only: bool) -> ConnectionProfile {
    ConnectionProfile {
        id: Uuid::new_v4(),
        name: format!("it-{}", if read_only { "ro" } else { "rw" }),
        kind: DbKind::MySql,
        host: env.host.clone(),
        port: env.port,
        database: env.database.clone(),
        username: env.user.clone(),
        ssl: SslConfig {
            mode: env.ssl_mode,
            root_cert_path: None,
        },
        read_only,
        statement_timeout_ms: 30_000,
        connect_timeout_ms: 10_000,
        tab_label: None,
        tab_color: None,
        ssh_tunnel: None,
    }
}

async fn connect(env: &TestEnv, read_only: bool) -> Arc<dyn DbSession> {
    let registry = DriverRegistry::with_defaults();
    let driver = registry
        .get(DbKind::MySql)
        .expect("mysql driver must be registered");
    driver
        .connect(
            &make_profile(env, read_only),
            ConnectCredentials::password_only(Some(&env.password)),
        )
        .await
        .expect("connect failed")
}

fn limits() -> QueryLimits {
    QueryLimits::default()
}

fn query(sql: &str) -> QueryRequest {
    QueryRequest {
        sql: sql.to_string(),
        confirmed_dangerous: false,
        max_rows: None,
    }
}

fn query_confirmed(sql: &str) -> QueryRequest {
    QueryRequest {
        sql: sql.to_string(),
        confirmed_dangerous: true,
        max_rows: None,
    }
}

fn first_cell(result: &StatementResult) -> Option<&str> {
    match result {
        StatementResult::Rows { result, .. } => result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|cell| cell.as_deref()),
        StatementResult::Command { .. } => None,
    }
}

fn rows_of(result: &StatementResult) -> &ResultSet {
    match result {
        StatementResult::Rows { result, .. } => result,
        other => panic!("expected Rows, got {other:?}"),
    }
}

const FIXTURE_SQL: &str = r#"
CREATE TABLE {S}.parent (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    name VARCHAR(255) NOT NULL COMMENT 'display name',
    note TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
) ENGINE=InnoDB COMMENT='parent table';
CREATE TABLE {S}.child (
    id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    parent_id BIGINT NOT NULL,
    amount DECIMAL(10,2) NOT NULL DEFAULT 0,
    doubled DECIMAL(12,2) GENERATED ALWAYS AS (amount * 2) STORED,
    CONSTRAINT child_parent_fk FOREIGN KEY (parent_id) REFERENCES {S}.parent(id) ON UPDATE RESTRICT ON DELETE CASCADE,
    CONSTRAINT child_parent_amount_key UNIQUE (parent_id, amount),
    INDEX child_amount_idx (amount DESC)
) ENGINE=InnoDB;
CREATE VIEW {S}.parent_view AS SELECT id, name FROM {S}.parent;
"#;

async fn setup_fixtures(rw: &Arc<dyn DbSession>, schema: &str) {
    let create = format!("CREATE DATABASE `{schema}` CHARACTER SET utf8mb4");
    rw.execute_query(&query(&create), &limits())
        .await
        .expect("create database failed");
    let sql = FIXTURE_SQL.replace("{S}", schema);
    rw.execute_query(&query(&sql), &limits())
        .await
        .expect("fixture setup failed");
}

/// Run `body` against a read-write session and a fresh `np_test_<8 hex>`
/// database. The database is dropped afterwards even when `body` panics.
async fn with_schema<F, Fut>(env: &TestEnv, body: F)
where
    F: FnOnce(Arc<dyn DbSession>, String) -> Fut,
    Fut: Future<Output = ()>,
{
    let rw = connect(env, false).await;
    let schema = format!("np_test_{}", &Uuid::new_v4().simple().to_string()[..8]);
    setup_fixtures(&rw, &schema).await;

    let result = AssertUnwindSafe(body(rw.clone(), schema.clone()))
        .catch_unwind()
        .await;

    let drop_sql = format!("DROP DATABASE `{schema}`");
    let _ = rw
        .execute_query(&query_confirmed(&drop_sql), &limits())
        .await;
    let _ = rw.disconnect().await;

    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn table_ref(schema: &str, name: &str) -> TableRef {
    TableRef {
        schema: schema.to_string(),
        name: name.to_string(),
    }
}

fn rows_request(schema: &str, table: &str) -> RowsRequest {
    RowsRequest {
        table: table_ref(schema, table),
        offset: 0,
        limit: 100,
        sort: Vec::new(),
        quick_filter: None,
    }
}

/// Accept both MySQL 8 (`bigint`) and MariaDB (`bigint(20)`) display forms.
fn assert_type_is(actual: Option<&str>, base: &str) {
    let actual = actual.unwrap_or_else(|| panic!("missing type name, expected {base}"));
    assert!(
        actual == base
            || actual.starts_with(&format!("{base}("))
            || actual.starts_with(&format!("{base} ")),
        "expected type `{base}`, got `{actual}`"
    );
}

// ---------------------------------------------------------------------------
// Connection / catalog
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_connection_and_server_info() {
    let Some(env) = test_env() else {
        return;
    };
    let registry = DriverRegistry::with_defaults();
    assert!(registry.contains(DbKind::MySql));
    let driver = registry
        .get(DbKind::MySql)
        .expect("mysql driver must be registered");

    let info = driver
        .test_connection(
            &make_profile(&env, true),
            ConnectCredentials::password_only(Some(&env.password)),
        )
        .await
        .expect("test_connection failed");
    assert_eq!(info.kind, DbKind::MySql);
    assert!(!info.version.is_empty(), "server version must not be empty");
    assert_eq!(info.database, env.database);
    assert_eq!(info.user.split('@').next().unwrap_or(""), env.user);
    assert_eq!(info.access_mode, AccessMode::ReadOnly);

    let session = connect(&env, false).await;
    assert_eq!(session.kind(), DbKind::MySql);
    assert_eq!(session.access_mode(), AccessMode::ReadWrite);

    let info = session.server_info().await.expect("server_info failed");
    assert_eq!(info.kind, DbKind::MySql);
    assert_eq!(info.database, env.database);
    assert_eq!(info.user.split('@').next().unwrap_or(""), env.user);
    assert_eq!(info.access_mode, AccessMode::ReadWrite);

    let rtt = session.ping().await.expect("ping failed");
    assert!(rtt < Duration::from_secs(5), "ping took {rtt:?}");
    session.disconnect().await.expect("disconnect failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_without_default_database() {
    let Some(env) = test_env() else {
        return;
    };
    let mut profile = make_profile(&env, true);
    profile.database = String::new();
    profile
        .validate()
        .expect("empty database allowed for MySQL");
    let registry = DriverRegistry::with_defaults();
    let driver = registry.get(DbKind::MySql).expect("mysql driver");
    let session = driver
        .connect(
            &profile,
            ConnectCredentials::password_only(Some(&env.password)),
        )
        .await
        .expect("connect without default database");
    let info = session.server_info().await.expect("server_info");
    assert_eq!(info.database, "");
    session.disconnect().await.expect("disconnect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_schemas_and_tables() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        // User-visible schemas only.
        let schemas = rw.list_schemas(false).await.expect("list_schemas(false)");
        let ours = schemas
            .iter()
            .find(|s| s.name == schema)
            .expect("test database must be listed");
        assert!(!ours.is_system);
        assert!(ours.owner.is_none());
        for system in ["information_schema", "mysql", "performance_schema", "sys"] {
            assert!(
                !schemas.iter().any(|s| s.name.eq_ignore_ascii_case(system)),
                "system schema {system} must be hidden"
            );
        }

        // Including system schemas.
        let all = rw.list_schemas(true).await.expect("list_schemas(true)");
        // MySQL 9 reports SCHEMATA.SCHEMA_NAME with BINARY_FLAG and a
        // `_bin` collation; schema names must still come back as plain text,
        // never hex-encoded.
        for schema_info in &all {
            assert!(
                !schema_info.name.starts_with("\\x"),
                "schema name must not be hex-encoded: {}",
                schema_info.name
            );
        }
        assert!(
            all.iter().any(|s| s.name == "mysql"),
            "system schema `mysql` must be listed with its plain name"
        );
        for visible in &schemas {
            assert!(
                !visible.name.starts_with("\\x"),
                "schema name must not be hex-encoded: {}",
                visible.name
            );
        }
        let catalog = all
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case("information_schema"))
            .expect("information_schema must be listed when include_system");
        assert!(catalog.is_system);
        let ours = all
            .iter()
            .find(|s| s.name == schema)
            .expect("test database listed with include_system");
        assert!(!ours.is_system);

        // Relations in the test database.
        let tables = rw.list_tables(&schema).await.expect("list_tables");
        let find = |name: &str| {
            tables
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("relation {name} missing from list_tables"))
        };
        let parent = find("parent");
        assert_eq!(parent.kind, TableKind::Table);
        assert_eq!(parent.schema, schema);
        assert_eq!(parent.comment.as_deref(), Some("parent table"));
        if let Some(estimated) = parent.estimated_rows {
            assert!(estimated >= 0, "estimated_rows must not be negative");
        }
        assert!(
            parent.size_bytes.is_some_and(|size| size >= 0),
            "table size_bytes must be known and non-negative, got {:?}",
            parent.size_bytes
        );
        assert_eq!(find("child").kind, TableKind::Table);
        let view = find("parent_view");
        assert_eq!(view.kind, TableKind::View);
        assert_eq!(view.size_bytes, None, "views have no on-disk relation size");
        assert_eq!(view.comment, None, "MySQL's VIEW marker is not a comment");

        let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "list_tables must be sorted by name");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_table_schema_details() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        // ---- parent -------------------------------------------------------
        let parent = rw
            .get_table_schema(&table_ref(&schema, "parent"))
            .await
            .expect("parent schema");
        assert_eq!(parent.table.name, "parent");
        assert_eq!(parent.table.kind, TableKind::Table);
        assert_eq!(parent.table.comment.as_deref(), Some("parent table"));
        assert_eq!(parent.primary_key, vec!["id".to_string()]);

        let column_names: Vec<&str> = parent.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(column_names, vec!["id", "name", "note", "created_at"]);

        let id = &parent.columns[0];
        assert_eq!(id.ordinal, 1);
        assert_type_is(Some(&id.data_type), "bigint");
        assert!(!id.nullable);
        assert!(id.is_primary_key);
        assert_eq!(id.identity.as_deref(), Some("AUTO_INCREMENT"));
        assert!(id.generated.is_none());

        let name = &parent.columns[1];
        assert_eq!(name.ordinal, 2);
        assert_eq!(name.data_type, "varchar(255)");
        assert!(!name.nullable);
        assert!(!name.is_primary_key);
        assert_eq!(name.comment.as_deref(), Some("display name"));

        let note = &parent.columns[2];
        assert_type_is(Some(&note.data_type), "text");
        assert!(note.nullable);
        assert!(note.default.is_none());
        assert!(note.comment.is_none());

        let created_at = &parent.columns[3];
        assert_type_is(Some(&created_at.data_type), "timestamp");
        assert!(
            created_at
                .default
                .as_deref()
                .is_some_and(|d| d.to_ascii_lowercase().contains("current_timestamp")),
            "unexpected default: {:?}",
            created_at.default
        );

        let pk_index = parent
            .indexes
            .iter()
            .find(|i| i.is_primary)
            .expect("primary key index must be listed");
        assert!(pk_index.is_unique);
        assert_eq!(pk_index.method, "btree");
        assert_eq!(pk_index.columns, vec!["id".to_string()]);
        assert!(
            pk_index.definition.contains("PRIMARY KEY"),
            "unexpected index definition: {}",
            pk_index.definition
        );

        // ---- child --------------------------------------------------------
        let child = rw
            .get_table_schema(&table_ref(&schema, "child"))
            .await
            .expect("child schema");
        assert_eq!(child.primary_key, vec!["id".to_string()]);

        let child_id = &child.columns[0];
        assert_type_is(Some(&child_id.data_type), "int");
        assert_eq!(child_id.identity.as_deref(), Some("AUTO_INCREMENT"));

        let amount = child
            .columns
            .iter()
            .find(|c| c.name == "amount")
            .expect("amount column");
        assert_eq!(amount.data_type, "decimal(10,2)");
        assert_eq!(amount.ordinal, 3);
        assert!(
            amount.default.as_deref().is_some_and(|d| d.contains('0')),
            "unexpected amount default: {:?}",
            amount.default
        );

        let doubled = child
            .columns
            .iter()
            .find(|c| c.name == "doubled")
            .expect("doubled column");
        assert_eq!(doubled.generated.as_deref(), Some("STORED"));
        assert!(doubled.identity.is_none());

        let parent_id = child
            .columns
            .iter()
            .find(|c| c.name == "parent_id")
            .expect("parent_id column");
        assert!(!parent_id.nullable);

        let amount_idx = child
            .indexes
            .iter()
            .find(|i| i.name == "child_amount_idx")
            .expect("child_amount_idx");
        assert_eq!(amount_idx.columns, vec!["amount".to_string()]);
        assert!(!amount_idx.is_unique);
        assert!(!amount_idx.is_primary);
        assert_eq!(amount_idx.method, "btree");

        let unique_idx = child
            .indexes
            .iter()
            .find(|i| i.name == "child_parent_amount_key")
            .expect("child_parent_amount_key");
        assert!(unique_idx.is_unique);
        assert!(!unique_idx.is_primary);
        assert_eq!(
            unique_idx.columns,
            vec!["parent_id".to_string(), "amount".to_string()]
        );

        assert_eq!(child.foreign_keys.len(), 1);
        let fk = &child.foreign_keys[0];
        assert_eq!(fk.name, "child_parent_fk");
        assert_eq!(fk.columns, vec!["parent_id".to_string()]);
        assert_eq!(fk.referenced_schema, schema);
        assert_eq!(fk.referenced_table, "parent");
        assert_eq!(fk.referenced_columns, vec!["id".to_string()]);
        assert_eq!(fk.on_update, "RESTRICT");
        assert_eq!(fk.on_delete, "CASCADE");

        // ---- view ---------------------------------------------------------
        let view = rw
            .get_table_schema(&table_ref(&schema, "parent_view"))
            .await
            .expect("view schema");
        assert_eq!(view.table.kind, TableKind::View);
        let view_columns: Vec<&str> = view.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(view_columns, vec!["id", "name"]);
        assert!(view.primary_key.is_empty());
        assert!(view.indexes.is_empty());

        // ---- missing relation ---------------------------------------------
        let err = rw
            .get_table_schema(&table_ref(&schema, "does_not_exist"))
            .await
            .expect_err("missing table must be NotFound");
        match err {
            DbError::NotFound(name) => assert!(name.contains("does_not_exist")),
            other => panic!("expected NotFound, got {other:?}"),
        }
    })
    .await;
}

// ---------------------------------------------------------------------------
// Row browser
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_rows_paging_sort_filter_null_and_truncation() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        let seed = format!(
            "INSERT INTO {schema}.parent (name, note) VALUES \
             ('Alpha', 'apple'), \
             ('beta', NULL), \
             ('Gamma', 'cherry'), \
             ('delta', 'a_b'), \
             ('epsilon', 'axb'), \
             ('100% done', '100%'), \
             ('zeta', 'zebra'); \
             UPDATE {schema}.parent SET name = 'äöü😀xyz' WHERE id = 7;"
        );
        rw.execute_query(&query(&seed), &limits())
            .await
            .expect("seed failed");

        // -------- default sort (primary key ASC) + paging ------------------
        let mut req = rows_request(&schema, "parent");
        req.limit = 3;
        let page1 = rw.get_rows(&req, &limits()).await.expect("page 1");
        assert_eq!(page1.offset, 0);
        assert_eq!(page1.limit, 3);
        assert!(page1.elapsed_ms >= 0.0);
        let result = &page1.result;
        assert_eq!(
            result
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name", "note", "created_at"]
        );
        assert_type_is(result.columns[0].type_name.as_deref(), "bigint");
        assert_eq!(result.columns[1].type_name.as_deref(), Some("varchar(255)"));
        assert_type_is(result.columns[2].type_name.as_deref(), "text");
        assert_type_is(result.columns[3].type_name.as_deref(), "timestamp");
        assert_eq!(result.row_count, 3);
        assert!(result.has_more);
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0][0].as_deref(), Some("1"));
        assert_eq!(result.rows[0][1].as_deref(), Some("Alpha"));
        assert_eq!(result.rows[0][2].as_deref(), Some("apple"));
        assert_eq!(result.rows[1][0].as_deref(), Some("2"));
        assert_eq!(result.rows[1][2], None, "SQL NULL must arrive as None");
        assert_eq!(result.rows[2][0].as_deref(), Some("3"));
        assert!(result.rows[0][3].is_some(), "created_at must be text");
        assert!(result.truncated_cells.is_empty());

        req.offset = 3;
        let page2 = rw.get_rows(&req, &limits()).await.expect("page 2");
        assert_eq!(page2.offset, 3);
        assert_eq!(page2.result.row_count, 3);
        assert!(page2.result.has_more);
        assert_eq!(page2.result.rows[0][0].as_deref(), Some("4"));

        req.offset = 6;
        let page3 = rw.get_rows(&req, &limits()).await.expect("page 3");
        assert_eq!(page3.result.row_count, 1);
        assert!(!page3.result.has_more);
        assert_eq!(page3.result.rows[0][0].as_deref(), Some("7"));

        req.offset = 100;
        let empty = rw.get_rows(&req, &limits()).await.expect("beyond end");
        assert_eq!(empty.result.row_count, 0);
        assert!(!empty.result.has_more);
        assert!(empty.result.rows.is_empty());

        // -------- limit clamping -------------------------------------------
        let mut clamped = rows_request(&schema, "parent");
        clamped.limit = 0;
        let page = rw.get_rows(&clamped, &limits()).await.expect("limit 0");
        assert_eq!(page.limit, 1, "limit must be clamped to at least 1");
        assert_eq!(page.result.row_count, 1);
        assert!(page.result.has_more);

        clamped.limit = u32::MAX;
        let page = rw.get_rows(&clamped, &limits()).await.expect("huge limit");
        assert_eq!(
            page.limit as usize,
            limits().effective_max_rows(),
            "limit must be clamped to the configured max_rows"
        );
        assert_eq!(page.result.row_count, 7);
        assert!(!page.result.has_more);

        // -------- sorting ---------------------------------------------------
        let mut sorted = rows_request(&schema, "parent");
        sorted.sort = vec![SortSpec {
            column: "id".into(),
            direction: SortDirection::Desc,
        }];
        sorted.limit = 2;
        let page = rw.get_rows(&sorted, &limits()).await.expect("sort id desc");
        assert_eq!(page.result.rows[0][0].as_deref(), Some("7"));
        assert_eq!(page.result.rows[1][0].as_deref(), Some("6"));
        assert!(page.result.has_more);

        // note ASC NULLS LAST: the NULL row (id 2) must come last.
        let mut by_note = rows_request(&schema, "parent");
        by_note.sort = vec![SortSpec {
            column: "note".into(),
            direction: SortDirection::Asc,
        }];
        let page = rw
            .get_rows(&by_note, &limits())
            .await
            .expect("sort note asc");
        assert_eq!(page.result.row_count, 7);
        let last = page.result.rows.last().expect("rows");
        assert_eq!(last[0].as_deref(), Some("2"));
        assert_eq!(last[2], None);
        for row in &page.result.rows[..6] {
            assert!(row[2].is_some(), "NULL must sort last");
        }

        // note DESC NULLS LAST: "zebra" is greatest in any collation, NULL last.
        by_note.sort = vec![SortSpec {
            column: "note".into(),
            direction: SortDirection::Desc,
        }];
        let page = rw
            .get_rows(&by_note, &limits())
            .await
            .expect("sort note desc");
        assert_eq!(page.result.rows[0][0].as_deref(), Some("7"));
        assert_eq!(page.result.rows[0][2].as_deref(), Some("zebra"));
        let last = page.result.rows.last().expect("rows");
        assert_eq!(last[0].as_deref(), Some("2"));
        assert_eq!(last[2], None);

        // unknown sort column → InvalidInput
        let mut bad_sort = rows_request(&schema, "parent");
        bad_sort.sort = vec![SortSpec {
            column: "no_such_column".into(),
            direction: SortDirection::Asc,
        }];
        let err = rw
            .get_rows(&bad_sort, &limits())
            .await
            .expect_err("bad sort column");
        assert!(matches!(err, DbError::InvalidInput(_)), "got {err:?}");

        // -------- quick filter ----------------------------------------------
        let mut filtered = rows_request(&schema, "parent");
        filtered.quick_filter = Some("alpha".into());
        let page = rw
            .get_rows(&filtered, &limits())
            .await
            .expect("filter alpha");
        assert_eq!(page.result.row_count, 1);
        assert_eq!(page.result.rows[0][0].as_deref(), Some("1"));
        assert!(!page.result.has_more);

        // `_` must be matched literally (only 'a_b', not 'axb'/'apple')
        filtered.quick_filter = Some("a_b".into());
        let page = rw.get_rows(&filtered, &limits()).await.expect("filter a_b");
        assert_eq!(page.result.row_count, 1);
        assert_eq!(page.result.rows[0][0].as_deref(), Some("4"));

        // `%` must be matched literally (only the row containing '100%')
        filtered.quick_filter = Some("100%".into());
        let page = rw
            .get_rows(&filtered, &limits())
            .await
            .expect("filter 100%");
        assert_eq!(page.result.row_count, 1);
        assert_eq!(page.result.rows[0][0].as_deref(), Some("6"));

        // The SQL handed to the editor selects the same rows as the fetch.
        for term in ["a_b", "100%"] {
            filtered.quick_filter = Some(term.into());
            let page = rw.get_rows(&filtered, &limits()).await.expect("fetch");
            let columns: Vec<String> = page.result.columns.iter().map(|c| c.name.clone()).collect();
            let pk = ["id".to_string()];
            let sql =
                editor_rows_sql(SqlDialect::MySql, &filtered, &columns, &pk).expect("editor sql");
            let out = rw
                .execute_query(&query(&sql), &limits())
                .await
                .expect("editor sql runs");
            assert_eq!(rows_of(&out.results[0]).row_count, page.result.row_count);
        }

        // empty filter behaves like "no filter"
        filtered.quick_filter = Some(String::new());
        let page = rw
            .get_rows(&filtered, &limits())
            .await
            .expect("empty filter");
        assert_eq!(page.result.row_count, 7);

        // no match
        filtered.quick_filter = Some("does-not-occur-anywhere".into());
        let page = rw.get_rows(&filtered, &limits()).await.expect("no match");
        assert_eq!(page.result.row_count, 0);
        assert!(!page.result.has_more);

        // -------- cell truncation (char-boundary safe) ----------------------
        let tight = QueryLimits {
            max_rows: 500,
            max_cell_chars: 4,
        };
        let page = rw
            .get_rows(&rows_request(&schema, "parent"), &tight)
            .await
            .expect("truncation");
        assert_eq!(page.result.row_count, 7);
        assert_eq!(page.result.rows[0][1].as_deref(), Some("Alph"));
        assert_eq!(page.result.rows[0][2].as_deref(), Some("appl"));
        assert_eq!(page.result.rows[1][1].as_deref(), Some("beta"));
        assert_eq!(page.result.rows[1][2], None);
        // row 7 name is 'äöü😀xyz' → first 4 characters 'äöü😀'
        assert_eq!(page.result.rows[6][1].as_deref(), Some("äöü😀"));
        // exact-length and shorter values stay untouched
        assert_eq!(page.result.rows[3][2].as_deref(), Some("a_b"));
        assert_eq!(page.result.rows[4][2].as_deref(), Some("axb"));
        assert_eq!(page.result.rows[5][1].as_deref(), Some("100%"));
        assert_eq!(page.result.rows[5][2].as_deref(), Some("100%"));

        let mut recorded = page.result.truncated_cells.clone();
        recorded.sort_unstable();
        let expected = vec![
            [0, 1],
            [0, 2],
            [0, 3],
            [1, 3],
            [2, 1],
            [2, 2],
            [2, 3],
            [3, 1],
            [3, 3],
            [4, 1],
            [4, 3],
            [5, 1],
            [5, 3],
            [6, 1],
            [6, 2],
            [6, 3],
        ];
        assert_eq!(recorded, expected);
        for [row, col] in &page.result.truncated_cells {
            let cell = page.result.rows[*row as usize][*col as usize]
                .as_deref()
                .expect("truncated cell is not null");
            assert_eq!(cell.chars().count(), 4);
        }

        // -------- missing table ---------------------------------------------
        let err = rw
            .get_rows(&rows_request(&schema, "no_such_table"), &limits())
            .await
            .expect_err("missing table");
        assert!(matches!(err, DbError::NotFound(_)), "got {err:?}");
    })
    .await;
}

// ---------------------------------------------------------------------------
// SQL editor
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_query_single_multi_truncation_and_errors() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        // -------- single SELECT --------------------------------------------
        let out = rw
            .execute_query(
                &query("SELECT 42 AS answer, NULL AS nothing, 'x' AS letter"),
                &limits(),
            )
            .await
            .expect("single select");
        assert_eq!(out.results.len(), 1);
        assert!(out.elapsed_ms >= 0.0);
        match &out.results[0] {
            StatementResult::Rows {
                statement_index,
                result,
            } => {
                assert_eq!(*statement_index, 0);
                assert_eq!(
                    result
                        .columns
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>(),
                    vec!["answer", "nothing", "letter"]
                );
                assert_eq!(result.row_count, 1);
                assert!(!result.has_more);
                assert_eq!(
                    result.rows,
                    vec![vec![Some("42".to_string()), None, Some("x".to_string())]]
                );
                assert!(result.truncated_cells.is_empty());
            }
            other => panic!("expected Rows, got {other:?}"),
        }

        // -------- multi-statement: SELECT + INSERT + SELECT ----------------
        let sql = format!(
            "SELECT 1 AS a; \
             INSERT INTO {schema}.parent(name) VALUES ('multi-1'), ('multi-2'); \
             SELECT count(*) AS c FROM {schema}.parent"
        );
        let out = rw
            .execute_query(&query(&sql), &limits())
            .await
            .expect("multi");
        assert_eq!(out.results.len(), 3);
        match &out.results[0] {
            StatementResult::Rows {
                statement_index,
                result,
            } => {
                assert_eq!(*statement_index, 0);
                assert_eq!(result.rows[0][0].as_deref(), Some("1"));
            }
            other => panic!("expected Rows for statement 0, got {other:?}"),
        }
        match &out.results[1] {
            StatementResult::Command {
                statement_index,
                tag,
                rows_affected,
            } => {
                assert_eq!(*statement_index, 1);
                assert_eq!(*rows_affected, Some(2));
                assert_eq!(tag, "INSERT 0 2");
            }
            other => panic!("expected Command for statement 1, got {other:?}"),
        }
        match &out.results[2] {
            StatementResult::Rows {
                statement_index,
                result,
            } => {
                assert_eq!(*statement_index, 2);
                assert_eq!(result.rows[0][0].as_deref(), Some("2"));
            }
            other => panic!("expected Rows for statement 2, got {other:?}"),
        }

        // BEGIN/COMMIT work in RW mode and report command tags.
        let out = rw
            .execute_query(&query("BEGIN; SELECT 5 AS five; COMMIT"), &limits())
            .await
            .expect("transaction script");
        assert_eq!(out.results.len(), 3);
        match &out.results[0] {
            StatementResult::Command {
                tag, rows_affected, ..
            } => {
                assert_eq!(tag, "BEGIN");
                assert_eq!(*rows_affected, None);
            }
            other => panic!("expected Command BEGIN, got {other:?}"),
        }
        assert_eq!(rows_of(&out.results[1]).rows[0][0].as_deref(), Some("5"));
        match &out.results[2] {
            StatementResult::Command { tag, .. } => assert_eq!(tag, "COMMIT"),
            other => panic!("expected Command COMMIT, got {other:?}"),
        }

        // SET statement works in RW mode.
        let out = rw
            .execute_query(&query("SET SESSION sql_mode = ''"), &limits())
            .await
            .expect("SET in RW");
        match &out.results[0] {
            StatementResult::Command {
                tag, rows_affected, ..
            } => {
                assert_eq!(tag, "SET");
                assert_eq!(*rows_affected, None);
            }
            other => panic!("expected Command SET, got {other:?}"),
        }

        // -------- max_rows truncation sets has_more -------------------------
        let req = QueryRequest {
            sql: "WITH RECURSIVE seq AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM seq WHERE n < 10) SELECT n FROM seq".into(),
            confirmed_dangerous: false,
            max_rows: Some(3),
        };
        let out = rw.execute_query(&req, &limits()).await.expect("truncated");
        let result = rows_of(&out.results[0]);
        assert_eq!(result.row_count, 3);
        assert!(result.has_more);
        assert_eq!(result.rows[0][0].as_deref(), Some("1"));
        assert_eq!(result.rows[2][0].as_deref(), Some("3"));

        // Not truncated when the row count fits exactly.
        let req = QueryRequest {
            sql: "WITH RECURSIVE seq AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM seq WHERE n < 3) SELECT n FROM seq".into(),
            confirmed_dangerous: false,
            max_rows: Some(3),
        };
        let out = rw.execute_query(&req, &limits()).await.expect("exact fit");
        let result = rows_of(&out.results[0]);
        assert_eq!(result.row_count, 3);
        assert!(!result.has_more);

        // Truncation inside a multi-statement script: later statements still run.
        let req = QueryRequest {
            sql: "WITH RECURSIVE seq AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM seq WHERE n < 100) SELECT n FROM seq; SELECT 'after' AS marker".into(),
            confirmed_dangerous: false,
            max_rows: Some(2),
        };
        let out = rw
            .execute_query(&req, &limits())
            .await
            .expect("script truncation");
        assert_eq!(out.results.len(), 2);
        let result = rows_of(&out.results[0]);
        assert_eq!(result.row_count, 2);
        assert!(result.has_more);
        assert_eq!(first_cell(&out.results[1]), Some("after"));

        // Session is still usable after the client-side row cap.
        let out = rw
            .execute_query(&query("SELECT 7"), &limits())
            .await
            .expect("still usable");
        assert_eq!(first_cell(&out.results[0]), Some("7"));

        // -------- cell truncation in execute_query --------------------------
        let tight = QueryLimits {
            max_rows: 500,
            max_cell_chars: 3,
        };
        let out = rw
            .execute_query(&query("SELECT 'abcdef' AS s, 'äöüxyz' AS u"), &tight)
            .await
            .expect("cell truncation");
        let result = rows_of(&out.results[0]);
        assert_eq!(result.rows[0][0].as_deref(), Some("abc"));
        assert_eq!(result.rows[0][1].as_deref(), Some("äöü"));
        assert_eq!(result.truncated_cells, vec![[0, 0], [0, 1]]);

        // -------- empty / comment-only input --------------------------------
        let out = rw
            .execute_query(&query("  -- nothing to do\n ; "), &limits())
            .await
            .expect("empty");
        assert!(out.results.is_empty());

        // -------- SQL error: SQLSTATE + code in message ---------------------
        let err = rw
            .execute_query(
                &query(&format!(
                    "SELECT * FROM {schema}.definitely_missing_table_xyz"
                )),
                &limits(),
            )
            .await
            .expect_err("missing table must error");
        match err {
            DbError::Database {
                message, code, ..
            } => {
                assert_eq!(code.as_deref(), Some("42S02"));
                assert!(
                    message.contains("definitely_missing_table_xyz"),
                    "unexpected message: {message}"
                );
                assert!(message.contains("1146") || message.contains("error"));
            }
            other => panic!("expected Database error, got {other:?}"),
        }

        // Error in the middle of a script reports the database error.
        let err = rw
            .execute_query(
                &query(&format!(
                    "SELECT 1; SELECT * FROM {schema}.definitely_missing_table_xyz"
                )),
                &limits(),
            )
            .await
            .expect_err("script error");
        match err {
            DbError::Database { code, .. } => {
                assert_eq!(code.as_deref(), Some("42S02"));
            }
            other => panic!("expected Database error, got {other:?}"),
        }

        // Session remains usable after SQL errors.
        let out = rw
            .execute_query(&query("SELECT 'ok' AS status"), &limits())
            .await
            .expect("usable");
        assert_eq!(first_cell(&out.results[0]), Some("ok"));
    })
    .await;
}

// ---------------------------------------------------------------------------
// Read-only enforcement
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_session_enforcement() {
    let Some(env) = test_env() else {
        return;
    };
    let env_ref = &env;
    with_schema(&env, |rw, schema| async move {
        let ro = connect(env_ref, true).await;
        assert_eq!(ro.access_mode(), AccessMode::ReadOnly);
        assert_eq!(ro.kind(), DbKind::MySql);

        // Reads work.
        let out = ro
            .execute_query(&query("SELECT 1 AS one"), &limits())
            .await
            .expect("read in RO");
        assert_eq!(first_cell(&out.results[0]), Some("1"));

        // INSERT is rejected by the SQL guard (statement 0).
        let insert_sql = format!("INSERT INTO {schema}.parent(name) VALUES ('ro')");
        let err = ro
            .execute_query(&query(&insert_sql), &limits())
            .await
            .expect_err("INSERT must be rejected in RO");
        match err {
            DbError::ReadOnlyViolation {
                statement_index,
                reason,
            } => {
                assert_eq!(statement_index, 0);
                assert!(reason.contains("INSERT"), "unexpected reason: {reason}");
            }
            other => panic!("expected ReadOnlyViolation, got {other:?}"),
        }

        // Offending statement index points at the second statement.
        let err = ro
            .execute_query(
                &query(&format!("SELECT 1; DELETE FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect_err("second statement must be rejected");
        match err {
            DbError::ReadOnlyViolation {
                statement_index, ..
            } => assert_eq!(statement_index, 1),
            other => panic!("expected ReadOnlyViolation, got {other:?}"),
        }

        // Everything that could lift read-only state (or write) is rejected.
        let rejected = [
            "SET autocommit = 0".to_string(),
            "SET TRANSACTION READ WRITE".to_string(),
            "SET SESSION TRANSACTION READ WRITE".to_string(),
            "USE mysql".to_string(),
            "BEGIN".to_string(),
            "START TRANSACTION READ WRITE".to_string(),
            "COMMIT".to_string(),
            "ROLLBACK".to_string(),
            "SAVEPOINT s1".to_string(),
            "SELECT 1; SET autocommit = 0".to_string(),
            "SELECT 1; BEGIN".to_string(),
            "COMMIT; DELETE FROM information_schema.tables".to_string(),
            format!("SELECT * INTO OUTFILE '/tmp/np_test' FROM {schema}.parent"),
            format!("DROP TABLE {schema}.parent"),
            format!("/* SELECT 1 */ DELETE FROM {schema}.parent"),
            "PREPARE stmt FROM 'SELECT 1'".to_string(),
            "EXECUTE stmt".to_string(),
            "XA START 'x'".to_string(),
        ];
        for sql in rejected {
            match ro.execute_query(&query(&sql), &limits()).await {
                Err(DbError::ReadOnlyViolation { .. }) => {}
                other => panic!("expected ReadOnlyViolation for {sql:?}, got {other:?}"),
            }
        }

        // The database session itself is in read-only transaction mode.
        let server_read_only = match ro
            .execute_query(&query("SELECT @@session.transaction_read_only"), &limits())
            .await
        {
            Ok(out) => first_cell(&out.results[0]).map(str::to_string),
            Err(_) => {
                let out = ro
                    .execute_query(&query("SELECT @@session.tx_read_only"), &limits())
                    .await
                    .expect("read-only session variable");
                first_cell(&out.results[0]).map(str::to_string)
            }
        };
        assert!(
            matches!(server_read_only.as_deref(), Some("1") | Some("ON")),
            "expected server-side read-only session, got {server_read_only:?}"
        );

        // Still read-only after all rejected attempts.
        let out = rw
            .execute_query(
                &query(&format!("SELECT count(*) FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("count");
        assert_eq!(first_cell(&out.results[0]), Some("0"));

        // Export on a read-only session: reads allowed, writes rejected by guard.
        let mut buf: Vec<u8> = Vec::new();
        let written = ro
            .export_query(
                &format!("SELECT id FROM {schema}.parent"),
                ExportFormat::Csv,
                &mut buf,
            )
            .await
            .expect("RO export");
        assert_eq!(written, 0);
        assert!(buf.is_empty());

        let mut buf: Vec<u8> = Vec::new();
        let written = ro
            .export_query(
                &format!("SELECT id FROM {schema}.parent"),
                ExportFormat::Json,
                &mut buf,
            )
            .await
            .expect("RO json export");
        assert_eq!(written, 0);
        assert_eq!(String::from_utf8(buf).expect("utf8"), "[]");

        // With a row present, RO export works (via the rw session's insert).
        rw.execute_query(
            &query(&format!(
                "INSERT INTO {schema}.parent(name) VALUES ('visible')"
            )),
            &limits(),
        )
        .await
        .expect("seed for export");
        let mut buf: Vec<u8> = Vec::new();
        let written = ro
            .export_query(
                &format!("SELECT id, name FROM {schema}.parent ORDER BY id"),
                ExportFormat::Csv,
                &mut buf,
            )
            .await
            .expect("RO export with row");
        assert_eq!(written, 1);
        let csv = String::from_utf8(buf).expect("utf8");
        assert!(csv.starts_with("id,name\n"), "unexpected csv: {csv:?}");
        assert!(csv.contains("visible"));

        let mut buf: Vec<u8> = Vec::new();
        let err = ro
            .export_query(
                &format!("DELETE FROM {schema}.parent"),
                ExportFormat::Csv,
                &mut buf,
            )
            .await
            .expect_err("export must be rejected in RO");
        assert!(matches!(err, DbError::ReadOnlyViolation { .. }));

        ro.disconnect().await.expect("ro disconnect");
    })
    .await;
}

// ---------------------------------------------------------------------------
// Read-write guardrails
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_write_danger_guardrails() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        rw.execute_query(
            &query(&format!(
                "INSERT INTO {schema}.parent(name) VALUES ('a'), ('b'), ('c')"
            )),
            &limits(),
        )
        .await
        .expect("seed");

        // DELETE without WHERE → ConfirmationRequired, nothing executed.
        let err = rw
            .execute_query(&query(&format!("DELETE FROM {schema}.parent")), &limits())
            .await
            .expect_err("must require confirmation");
        match err {
            DbError::ConfirmationRequired { dangers } => {
                assert_eq!(dangers.len(), 1);
                assert_eq!(dangers[0].statement_index, 0);
                assert_eq!(dangers[0].kind, DangerKind::DeleteWithoutWhere);
                assert!(
                    dangers[0].snippet.starts_with("DELETE FROM"),
                    "unexpected snippet: {}",
                    dangers[0].snippet
                );
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }

        // Row count unchanged.
        let out = rw
            .execute_query(
                &query(&format!("SELECT count(*) FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("count");
        assert_eq!(first_cell(&out.results[0]), Some("3"));

        // A WHERE inside a subquery does not satisfy the guard.
        let err = rw
            .execute_query(
                &query(&format!(
                    "DELETE t FROM {schema}.parent t JOIN (SELECT 1 AS x WHERE false) s"
                )),
                &limits(),
            )
            .await
            .expect_err("subquery WHERE must not count");
        assert!(matches!(err, DbError::ConfirmationRequired { .. }));

        // With confirmation the DELETE executes.
        let out = rw
            .execute_query(
                &query_confirmed(&format!("DELETE FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("confirmed delete");
        match &out.results[0] {
            StatementResult::Command {
                rows_affected, tag, ..
            } => {
                assert_eq!(*rows_affected, Some(3));
                assert_eq!(tag, "DELETE 3");
            }
            other => panic!("expected Command, got {other:?}"),
        }

        // UPDATE without WHERE requires confirmation.
        rw.execute_query(
            &query(&format!("INSERT INTO {schema}.parent(name) VALUES ('d')")),
            &limits(),
        )
        .await
        .expect("second seed");
        let err = rw
            .execute_query(
                &query(&format!("UPDATE {schema}.parent SET note = 'x'")),
                &limits(),
            )
            .await
            .expect_err("update must require confirmation");
        match err {
            DbError::ConfirmationRequired { dangers } => {
                assert_eq!(dangers[0].kind, DangerKind::UpdateWithoutWhere);
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }

        // UPDATE with WHERE runs without confirmation.
        let out = rw
            .execute_query(
                &query(&format!(
                    "UPDATE {schema}.parent SET note = 'y' WHERE name = 'd'"
                )),
                &limits(),
            )
            .await
            .expect("update with where");
        match &out.results[0] {
            StatementResult::Command { rows_affected, .. } => {
                assert_eq!(*rows_affected, Some(1));
            }
            other => panic!("expected Command, got {other:?}"),
        }

        // DELETE with WHERE runs without confirmation.
        let out = rw
            .execute_query(
                &query(&format!("DELETE FROM {schema}.parent WHERE name = 'd'")),
                &limits(),
            )
            .await
            .expect("delete with where");
        match &out.results[0] {
            StatementResult::Command { rows_affected, .. } => {
                assert_eq!(*rows_affected, Some(1));
            }
            other => panic!("expected Command, got {other:?}"),
        }

        // DROP requires confirmation.
        let err = rw
            .execute_query(&query(&format!("DROP TABLE {schema}.child")), &limits())
            .await
            .expect_err("drop must require confirmation");
        match err {
            DbError::ConfirmationRequired { dangers } => {
                assert_eq!(dangers[0].kind, DangerKind::Drop);
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }

        // TRUNCATE inside a script: the dangerous statement's index is reported.
        let err = rw
            .execute_query(
                &query(&format!("SELECT 1; TRUNCATE {schema}.parent")),
                &limits(),
            )
            .await
            .expect_err("truncate must require confirmation");
        match err {
            DbError::ConfirmationRequired { dangers } => {
                assert_eq!(dangers.len(), 1);
                assert_eq!(dangers[0].statement_index, 1);
                assert_eq!(dangers[0].kind, DangerKind::Truncate);
            }
            other => panic!("expected ConfirmationRequired, got {other:?}"),
        }

        // EXPLAIN ANALYZE executes the DELETE → also requires confirmation.
        let err = rw
            .execute_query(
                &query(&format!("EXPLAIN ANALYZE DELETE FROM {schema}.child")),
                &limits(),
            )
            .await
            .expect_err("explain analyze delete must require confirmation");
        assert!(matches!(err, DbError::ConfirmationRequired { .. }));

        // None of the rejected statements took effect.
        let tables = rw.list_tables(&schema).await.expect("list_tables");
        assert!(tables.iter().any(|t| t.name == "child"));
        let out = rw
            .execute_query(
                &query(&format!("SELECT count(*) FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("count");
        assert_eq!(first_cell(&out.results[0]), Some("0"));

        // Plain EXPLAIN (no ANALYZE) is neither dangerous nor executed.
        rw.execute_query(
            &query(&format!(
                "INSERT INTO {schema}.parent(name) VALUES ('keep')"
            )),
            &limits(),
        )
        .await
        .expect("seed keep");
        let out = rw
            .execute_query(
                &query(&format!("EXPLAIN DELETE FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("plain explain");
        assert!(matches!(&out.results[0], StatementResult::Rows { .. }));
        let out = rw
            .execute_query(
                &query(&format!("SELECT count(*) FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("count");
        assert_eq!(first_cell(&out.results[0]), Some("1"));
    })
    .await;
}

// ---------------------------------------------------------------------------
// Trusted app-generated scripts (seed test data)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_script_runs_seed_script_and_refuses_read_only() {
    let Some(env) = test_env() else {
        return;
    };
    let env_ref = &env;
    with_schema(&env, |rw, schema| async move {
        let values = (1..=25)
            .map(|i| format!("('item {i}')"))
            .collect::<Vec<_>>()
            .join(", ");
        let seed_sql = format!(
            "CREATE TABLE {schema}.seed_items (\n\
                 id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,\n\
                 name VARCHAR(255) NOT NULL\n\
             );\n\
             BEGIN;\n\
             INSERT INTO {schema}.seed_items (name) VALUES {values};\n\
             COMMIT;"
        );
        rw.execute_script(&seed_sql)
            .await
            .expect("execute_script must run the seed");

        let out = rw
            .execute_query(
                &query(&format!("SELECT count(*) FROM {schema}.seed_items")),
                &limits(),
            )
            .await
            .expect("count after execute_script");
        assert_eq!(first_cell(&out.results[0]), Some("25"));

        // The session remains usable for ordinary guarded queries afterwards.
        let out = rw
            .execute_query(
                &query(&format!(
                    "SELECT name FROM {schema}.seed_items WHERE id = 7"
                )),
                &limits(),
            )
            .await
            .expect("select after execute_script");
        assert_eq!(first_cell(&out.results[0]), Some("item 7"));

        let ro = connect(env_ref, true).await;
        let err = ro
            .execute_script(&seed_sql)
            .await
            .expect_err("read-only session must refuse execute_script");
        assert!(
            matches!(err, DbError::ReadOnlyViolation { .. }),
            "got {err:?}"
        );
        ro.disconnect().await.expect("ro disconnect");
    })
    .await;
}

// ---------------------------------------------------------------------------
// Cancel & timeout
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancel_query_while_running() {
    let Some(env) = test_env() else {
        return;
    };
    let rw = connect(&env, false).await;

    let runner = rw.clone();
    let query_task = tokio::spawn(async move {
        let req = query("SELECT SLEEP(10)");
        runner.execute_query(&req, &limits()).await
    });

    tokio::time::sleep(Duration::from_millis(300)).await;
    rw.cancel_query()
        .await
        .expect("cancel request must be sent");

    let joined = tokio::time::timeout(Duration::from_secs(3), query_task)
        .await
        .expect("cancelled query must finish within 3s")
        .expect("query task must not panic");
    match joined {
        Err(DbError::Cancelled) => {}
        // MySQL/MariaDB's SLEEP() returns 1 when interrupted instead of
        // raising error 1317 when it is the only function in the query.
        Ok(outcome) => {
            assert_eq!(first_cell(&outcome.results[0]), Some("1"));
        }
        other => panic!("expected cancellation/interrupted SLEEP, got {other:?}"),
    }

    // The session is still usable after a cancellation.
    let out = rw
        .execute_query(&query("SELECT 1 AS one"), &limits())
        .await
        .expect("session usable after cancel");
    assert_eq!(first_cell(&out.results[0]), Some("1"));

    rw.disconnect().await.expect("disconnect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statement_timeout_maps_to_timeout() {
    let Some(env) = test_env() else {
        return;
    };
    let rw = connect(&env, false).await;

    rw.set_statement_timeout(200).await.expect("set timeout");
    let started = Instant::now();
    let err = rw
        .execute_query(
            &query("SELECT 1 FROM (SELECT 1) AS t WHERE SLEEP(2) = 0"),
            &limits(),
        )
        .await
        .expect_err("SLEEP(2) must hit the 200ms timeout");
    let elapsed = started.elapsed();
    match err {
        DbError::Timeout => {}
        other => panic!("expected DbError::Timeout, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout fired too late: {elapsed:?}"
    );

    // The session survives the timeout and can be restored.
    rw.set_statement_timeout(30_000)
        .await
        .expect("reset timeout");
    let out = rw
        .execute_query(&query("SELECT 1 AS one"), &limits())
        .await
        .expect("session usable after timeout");
    assert_eq!(first_cell(&out.results[0]), Some("1"));

    rw.disconnect().await.expect("disconnect");
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_csv_and_json() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        let seed = format!(
            "INSERT INTO {schema}.parent(name, note) VALUES \
             ('Alice', 'line1'), \
             ('Bob, \"B\"', NULL), \
             ('Cärol', 'äöü')"
        );
        rw.execute_query(&query(&seed), &limits())
            .await
            .expect("seed");

        let sql = format!("SELECT id, name, note FROM {schema}.parent ORDER BY id");

        // -------- CSV -------------------------------------------------------
        let mut csv_buf: Vec<u8> = Vec::new();
        let written = rw
            .export_query(&sql, ExportFormat::Csv, &mut csv_buf)
            .await
            .expect("csv export");
        assert_eq!(written, 3);
        let csv_text = String::from_utf8(csv_buf).expect("CSV must be UTF-8");
        assert_eq!(
            csv_text,
            "id,name,note\n1,Alice,line1\n2,\"Bob, \"\"B\"\"\",\n3,Cärol,äöü\n"
        );

        // -------- JSON ------------------------------------------------------
        let mut json_buf: Vec<u8> = Vec::new();
        let written = rw
            .export_query(&sql, ExportFormat::Json, &mut json_buf)
            .await
            .expect("json export");
        assert_eq!(written, 3);
        let value: serde_json::Value =
            serde_json::from_slice(&json_buf).expect("JSON export must parse");
        let arr = value.as_array().expect("JSON export must be an array");
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["id"], "1");
        assert_eq!(arr[0]["name"], "Alice");
        assert_eq!(arr[0]["note"], "line1");
        assert_eq!(arr[0].as_object().expect("object").len(), 3);
        assert_eq!(arr[1]["name"], "Bob, \"B\"");
        assert!(arr[1]["note"].is_null());
        assert_eq!(arr[2]["name"], "Cärol");
        assert_eq!(arr[2]["note"], "äöü");

        // -------- only the first result set with rows is exported -----------
        let mut multi_buf: Vec<u8> = Vec::new();
        let written = rw
            .export_query(
                "SELECT 1 AS a WHERE false; SELECT 2 AS b; SELECT 3 AS c",
                ExportFormat::Csv,
                &mut multi_buf,
            )
            .await
            .expect("multi export");
        assert_eq!(written, 1);
        assert_eq!(
            String::from_utf8(multi_buf).expect("utf8"),
            "b\n2\n",
            "the first result set with rows must be exported"
        );

        // -------- empty result sets -----------------------------------------
        let mut empty_json: Vec<u8> = Vec::new();
        let written = rw
            .export_query(
                "SELECT 1 AS a WHERE false",
                ExportFormat::Json,
                &mut empty_json,
            )
            .await
            .expect("empty json export");
        assert_eq!(written, 0);
        assert_eq!(String::from_utf8(empty_json).expect("utf8"), "[]");

        let mut empty_csv: Vec<u8> = Vec::new();
        let written = rw
            .export_query(
                "SELECT 1 AS a WHERE false",
                ExportFormat::Csv,
                &mut empty_csv,
            )
            .await
            .expect("empty csv export");
        assert_eq!(written, 0);
        assert!(empty_csv.is_empty());

        // -------- read-write export rejects dangerous statements ------------
        let mut buf: Vec<u8> = Vec::new();
        let err = rw
            .export_query(
                &format!("DELETE FROM {schema}.parent"),
                ExportFormat::Csv,
                &mut buf,
            )
            .await
            .expect_err("dangerous export must be rejected");
        assert!(matches!(err, DbError::InvalidInput(_)), "got {err:?}");

        // Nothing was deleted.
        let out = rw
            .execute_query(
                &query(&format!("SELECT count(*) FROM {schema}.parent")),
                &limits(),
            )
            .await
            .expect("count");
        assert_eq!(first_cell(&out.results[0]), Some("3"));
    })
    .await;
}

// ---------------------------------------------------------------------------
// Value conversion (odd MySQL types)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn odd_mysql_types_render_consistently() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        // Relax sql_mode so a zero DATE can be stored on MySQL 8 as well.
        rw.execute_query(&query("SET SESSION sql_mode = ''"), &limits())
            .await
            .expect("relax sql_mode");
        let create = format!(
            "CREATE TABLE {schema}.odd_types (\
                 id INT PRIMARY KEY, \
                 ub BIGINT UNSIGNED, \
                 decval DECIMAL(30,10), \
                 f FLOAT, \
                 d DOUBLE, \
                 y YEAR, \
                 b BIT(8), \
                 b1 BIT(1), \
                 bl BLOB, \
                 vb VARBINARY(16), \
                 j JSON, \
                 e ENUM('a','b'), \
                 s SET('x','y'), \
                 dt DATETIME(3), \
                 tm TIME(3), \
                 d0 DATE, \
                 bintxt VARCHAR(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin\
             ) ENGINE=InnoDB"
        );
        rw.execute_query(&query(&create), &limits())
            .await
            .expect("create odd_types");
        let insert = format!(
            "INSERT INTO {schema}.odd_types VALUES (\
                 1, \
                 18446744073709551615, \
                 12345678901234567890.1234567890, \
                 1.5, \
                 2.25, \
                 2024, \
                 b'101', \
                 b'1', \
                 X'DEADBEEF', \
                 X'00FF', \
                 '{{\"a\":1}}', \
                 'b', \
                 'x,y', \
                 '2024-01-02 03:04:05.678', \
                 '-12:34:56.789', \
                 '0000-00-00', \
                 'MixedCase_sys'\
             )"
        );
        rw.execute_query(&query(&insert), &limits())
            .await
            .expect("insert odd_types");

        let assert_cells = |cells: &[Option<String>], source: &str| {
            assert_eq!(cells[0].as_deref(), Some("1"), "{source}: id");
            assert_eq!(
                cells[1].as_deref(),
                Some("18446744073709551615"),
                "{source}: unsigned bigint max"
            );
            assert_eq!(
                cells[2].as_deref(),
                Some("12345678901234567890.1234567890"),
                "{source}: decimal exact"
            );
            assert_eq!(cells[3].as_deref(), Some("1.5"), "{source}: float");
            assert_eq!(cells[4].as_deref(), Some("2.25"), "{source}: double");
            assert_eq!(cells[5].as_deref(), Some("2024"), "{source}: year");
            assert_eq!(cells[6].as_deref(), Some("b'00000101'"), "{source}: bit(8)");
            assert_eq!(cells[7].as_deref(), Some("1"), "{source}: bit(1)");
            assert_eq!(cells[8].as_deref(), Some("\\xdeadbeef"), "{source}: blob");
            assert_eq!(cells[9].as_deref(), Some("\\x00ff"), "{source}: varbinary");
            let json = cells[10].as_deref().unwrap_or_default();
            assert!(
                json.contains("\"a\"") && json.contains('1'),
                "{source}: json {json}"
            );
            assert_eq!(cells[11].as_deref(), Some("b"), "{source}: enum");
            assert_eq!(cells[12].as_deref(), Some("x,y"), "{source}: set");
            let dt = cells[13].as_deref().unwrap_or_default();
            assert!(
                dt.starts_with("2024-01-02 03:04:05.678"),
                "{source}: datetime {dt}"
            );
            let tm = cells[14].as_deref().unwrap_or_default();
            assert!(tm.starts_with("-12:34:56.789"), "{source}: time {tm}");
            assert_eq!(
                cells[15].as_deref(),
                Some("0000-00-00"),
                "{source}: zero date"
            );
            assert_eq!(
                cells[16].as_deref(),
                Some("MixedCase_sys"),
                "{source}: utf8mb4_bin text must render as text"
            );
        };

        // Text protocol (execute_query).
        let out = rw
            .execute_query(
                &query(&format!("SELECT * FROM {schema}.odd_types")),
                &limits(),
            )
            .await
            .expect("select odd_types");
        let text_result = rows_of(&out.results[0]);
        assert_eq!(text_result.row_count, 1);
        assert_cells(&text_result.rows[0], "execute_query");
        let type_name_of = |name: &str| {
            text_result
                .columns
                .iter()
                .find(|column| column.name == name)
                .and_then(|column| column.type_name.as_deref())
        };
        assert_eq!(type_name_of("bl"), Some("blob"));
        assert_eq!(type_name_of("vb"), Some("varbinary"));
        assert_eq!(type_name_of("bintxt"), Some("varchar"));

        // Binary protocol (get_rows).
        let page = rw
            .get_rows(&rows_request(&schema, "odd_types"), &limits())
            .await
            .expect("get_rows odd_types");
        assert_eq!(page.result.row_count, 1);
        assert_cells(&page.result.rows[0], "get_rows");
        let unsigned = page.result.columns[1]
            .type_name
            .as_deref()
            .unwrap_or_default();
        assert!(
            unsigned.starts_with("bigint") && unsigned.ends_with("unsigned"),
            "unexpected unsigned type: {unsigned}"
        );
        assert_eq!(
            page.result.columns[2].type_name.as_deref(),
            Some("decimal(30,10)")
        );
        assert_eq!(page.result.columns[6].type_name.as_deref(), Some("bit(8)"));
        assert_eq!(page.result.columns[8].type_name.as_deref(), Some("blob"));
        assert_eq!(
            page.result.columns[9].type_name.as_deref(),
            Some("varbinary(16)")
        );
        assert_eq!(
            page.result.columns[11].type_name.as_deref(),
            Some("enum('a','b')")
        );
    })
    .await;
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_is_idempotent_and_closes_session() {
    let Some(env) = test_env() else {
        return;
    };
    let rw = connect(&env, false).await;
    let out = rw
        .execute_query(&query("SELECT 1"), &limits())
        .await
        .expect("select before disconnect");
    assert_eq!(first_cell(&out.results[0]), Some("1"));

    rw.disconnect().await.expect("first disconnect");
    rw.disconnect()
        .await
        .expect("second disconnect must be a no-op");

    let is_closed_error =
        |err: DbError| matches!(&err, DbError::Connection(message) if message == "session closed");

    let err = rw.server_info().await.expect_err("server_info after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
    let err = rw.ping().await.expect_err("ping after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
    let err = rw
        .execute_query(&query("SELECT 1"), &limits())
        .await
        .expect_err("execute after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
    let err = rw
        .list_schemas(false)
        .await
        .expect_err("list_schemas after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
    let err = rw
        .set_statement_timeout(1000)
        .await
        .expect_err("set_statement_timeout after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
    let err = rw.cancel_query().await.expect_err("cancel after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
    let mut buf: Vec<u8> = Vec::new();
    let err = rw
        .export_query("SELECT 1", ExportFormat::Csv, &mut buf)
        .await
        .expect_err("export after close");
    assert!(is_closed_error(err.clone()), "got {err:?}");
}

// ---------------------------------------------------------------------------
// SSH tunnel
// ---------------------------------------------------------------------------

fn test_ssh_env() -> Option<(String, u16, String, SecretString, Option<String>)> {
    let Some(host) = std::env::var("NULLPUNKT_TEST_SSH_HOST")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        println!("skipping: NULLPUNKT_TEST_SSH_HOST not set");
        return None;
    };
    let Some(port) = std::env::var("NULLPUNKT_TEST_SSH_PORT")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        println!("skipping: NULLPUNKT_TEST_SSH_PORT not set");
        return None;
    };
    let Some(username) = std::env::var("NULLPUNKT_TEST_SSH_USER")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        println!("skipping: NULLPUNKT_TEST_SSH_USER not set");
        return None;
    };
    let Some(password) = std::env::var("NULLPUNKT_TEST_SSH_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty())
    else {
        println!("skipping: NULLPUNKT_TEST_SSH_PASSWORD not set");
        return None;
    };
    let port = port
        .parse()
        .expect("NULLPUNKT_TEST_SSH_PORT must be a number");
    let key_path = std::env::var("NULLPUNKT_TEST_SSH_KEY")
        .ok()
        .filter(|value| !value.is_empty());
    Some((host, port, username, SecretString::from(password), key_path))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ssh_tunnel_connects_through_jump_host_when_configured() {
    let Some((ssh_host, ssh_port, ssh_user, ssh_secret, ssh_key)) = test_ssh_env() else {
        return;
    };
    let Some(env) = test_env() else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let known_hosts =
        Arc::new(KnownHostsStore::file(dir.path().join("known_hosts")).expect("known hosts store"));
    let registry = DriverRegistry::with_known_hosts(Arc::clone(&known_hosts));
    let driver = registry
        .get(DbKind::MySql)
        .expect("mysql driver must be registered");

    let mut profile = make_profile(&env, true);
    profile.ssh_tunnel = Some(SshTunnelConfig {
        enabled: true,
        host: ssh_host,
        port: ssh_port,
        username: ssh_user,
        auth: match ssh_key {
            Some(key_path) => SshAuthMethod::PrivateKey { key_path },
            None => SshAuthMethod::Password,
        },
    });
    profile.validate().expect("valid tunnelled profile");

    let credentials = ConnectCredentials::new(Some(&env.password), Some(&ssh_secret));
    let session = driver
        .connect(&profile, credentials)
        .await
        .expect("connect through SSH tunnel");
    let info = session.server_info().await.expect("server info");
    assert!(!info.version.is_empty());
    let out = session
        .execute_query(&query("SELECT 1"), &limits())
        .await
        .expect("query through tunnel");
    assert_eq!(first_cell(&out.results[0]), Some("1"));
    session.disconnect().await.expect("disconnect");

    // First connection recorded the jump host key in the app-owned file.
    assert!(known_hosts.path().is_some_and(|path| path.exists()));

    // A second connect matches the recorded key and succeeds again.
    let credentials = ConnectCredentials::new(Some(&env.password), Some(&ssh_secret));
    let session = driver
        .connect(&profile, credentials)
        .await
        .expect("second connect through SSH tunnel");
    session.disconnect().await.expect("disconnect");
}

// ---------------------------------------------------------------------------
// Column sources and guarded reads
// ---------------------------------------------------------------------------

fn source(schema: &str, table: &str, column: &str) -> Option<ColumnSource> {
    Some(ColumnSource {
        table: table_ref(schema, table),
        column: column.to_string(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn column_sources_of_reads() {
    let Some(env) = test_env() else {
        return;
    };
    with_schema(&env, |rw, schema| async move {
        let sources = async |sql: String| {
            rw.column_sources(&sql.replace("{S}", &schema))
                .await
                .unwrap_or_else(|e| panic!("column_sources({sql}): {e}"))
        };
        let id = source(&schema, "parent", "id");
        let name = source(&schema, "parent", "name");

        assert_eq!(
            sources("SELECT id, name FROM {S}.parent".into()).await,
            [id.clone(), name.clone()]
        );
        assert_eq!(
            sources("SELECT p.name AS n, p.id AS i FROM {S}.parent AS p".into()).await,
            [name.clone(), id.clone()]
        );
        assert_eq!(
            sources(
                "SELECT c.id, p.name FROM {S}.child c JOIN {S}.parent p ON p.id = c.parent_id"
                    .into()
            )
            .await,
            [source(&schema, "child", "id"), name.clone()]
        );
        assert_eq!(
            sources("SELECT id + 1, id FROM {S}.parent".into()).await,
            [None, id.clone()]
        );
        assert_eq!(
            sources("SELECT id FROM {S}.parent UNION SELECT parent_id FROM {S}.child".into()).await,
            [None]
        );
        // Depending on the server, a view reports itself, its base table or
        // nothing, but never a pair that does not exist.
        let from_view = sources("SELECT id FROM {S}.parent_view".into()).await;
        assert!(
            from_view == [None]
                || from_view == [id.clone()]
                || from_view == [source(&schema, "parent_view", "id")],
            "{from_view:?}"
        );
        assert!(
            sources("SELECT id FROM (SELECT id FROM {S}.child) AS parent".into())
                .await
                .is_empty()
        );

        let error = rw.column_sources("SELECT 1; SELECT 2").await.unwrap_err();
        assert!(
            matches!(error, DbError::ReadOnlyViolation { .. }),
            "{error:?}"
        );
    })
    .await;
}

/// Creates `add_parent`, which inserts a row. Its body needs `;`, which the
/// statement splitter would cut apart, so this uses the client library directly.
async fn create_writing_function(env: &TestEnv, schema: &str) {
    let mut opts = OptsBuilder::default()
        .ip_or_hostname(env.host.clone())
        .tcp_port(env.port)
        .user(Some(env.user.clone()))
        .pass(Some(env.password.expose_secret().to_string()))
        .prefer_socket(false);
    if env.ssl_mode != SslMode::Disable {
        opts = opts.ssl_opts(
            SslOpts::default()
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true),
        );
    }
    let mut conn = Conn::new(opts).await.expect("direct connect");
    conn.query_drop(format!(
        "CREATE FUNCTION `{schema}`.add_parent(p_name VARCHAR(255)) RETURNS INT \
         DETERMINISTIC MODIFIES SQL DATA \
         BEGIN INSERT INTO `{schema}`.parent(name) VALUES (p_name); RETURN 1; END"
    ))
    .await
    .expect("create function (needs log_bin_trust_function_creators with binary logging)");
    conn.disconnect().await.expect("direct disconnect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_read_is_read_only_on_a_read_write_session() {
    let Some(env) = test_env() else {
        return;
    };
    let env = &env;
    with_schema(env, |rw, schema| async move {
        let parent = format!("{schema}.parent");
        for sql in [
            "SELECT 1; SELECT 2".to_string(),
            format!("INSERT INTO {parent}(name) VALUES ('x')"),
            format!("SELECT * INTO {schema}.copied FROM {parent}"),
        ] {
            let error = rw.execute_read(&sql, None, &limits()).await.unwrap_err();
            assert!(
                matches!(error, DbError::ReadOnlyViolation { .. }),
                "{sql}: {error:?}"
            );
        }

        create_writing_function(env, &schema).await;
        let error = rw
            .execute_read(
                &format!("SELECT {schema}.add_parent('nope')"),
                None,
                &limits(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, DbError::Database { code, .. } if code.as_deref() == Some("25006")),
            "{error:?}"
        );
        // A statement without a transaction must not leave the one-shot behind.
        rw.execute_read("SELECT 1", None, &limits())
            .await
            .expect("execute_read without tables");

        rw.execute_query(
            &query(&format!("INSERT INTO {parent}(name) VALUES ('after')")),
            &limits(),
        )
        .await
        .expect("a normal insert still works");
        let count = format!("SELECT count(*) FROM {parent} WHERE name IN ('nope', 'after')");
        let outcome = rw
            .execute_read(&count, None, &limits())
            .await
            .expect("execute_read");
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(first_cell(&outcome.results[0]), Some("1"));

        // An open transaction is refused and left intact.
        rw.execute_query(&query("START TRANSACTION"), &limits())
            .await
            .expect("begin");
        rw.execute_query(
            &query(&format!("INSERT INTO {parent}(name) VALUES ('pending')")),
            &limits(),
        )
        .await
        .expect("insert in transaction");
        let error = rw
            .execute_read("SELECT 1", None, &limits())
            .await
            .unwrap_err();
        assert!(matches!(error, DbError::InvalidInput(_)), "{error:?}");
        rw.column_sources(&format!("SELECT id FROM {parent}"))
            .await
            .expect("column_sources in transaction");
        let pending = format!("SELECT count(*) FROM {parent} WHERE name = 'pending'");
        let outcome = rw
            .execute_query(&query(&pending), &limits())
            .await
            .expect("transaction still usable");
        assert_eq!(first_cell(&outcome.results[0]), Some("1"));
        rw.execute_query(&query("ROLLBACK"), &limits())
            .await
            .expect("rollback");
        let outcome = rw
            .execute_read(&pending, None, &limits())
            .await
            .expect("execute_read after rollback");
        assert_eq!(first_cell(&outcome.results[0]), Some("0"));
    })
    .await;
}
