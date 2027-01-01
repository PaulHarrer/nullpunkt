# Nullpunkt — Architecture

Nullpunkt is a minimal, secure desktop database client. It is a single native
Rust application with a Rune UI: PostgreSQL and MySQL/MariaDB are supported
engines, and the workspace is split into a UI-independent database core, a
UI-independent application core, and a native desktop front end.

The previous phases delivered:

1. the Cargo workspace and `crates/db-core` (drivers, SQL guardrails, DTOs,
   export, secret store, PostgreSQL + SSH);
2. OS-keyring-backed secret storage, profile persistence and the application
   core;
3. the native Rune shell, sidebar/explorer, connection manager, command
   palette, theming and data/Structure/SQL tabs;
4. the MCP integration (loopback endpoint, `--mcp` stdio bridge, read-only
   tools and UI proposals);
5. PostgreSQL backup and restore through external `pg_dump`, `pg_restore` and
   `psql` tools;
6. a native-only release: the previous desktop shell and browser frontend were
   removed, leaving one binary that embeds its icon/version resource and ships
   through Rune's bundler.

## Workspace layout

```
Cargo.toml                    virtual workspace (resolver 3), shared deps + profiles
crates/db-core/               package nullpunkt-db-core, lib db_core
  src/
    lib.rs                    #![forbid(unsafe_code)], re-exports
    error.rs                  DbError + flat DbErrorDto (camelCase)
    kind.rs                   DbKind (Postgres, MySql, Sqlite, Mssql) + badge/default port
    config.rs                 ConnectionProfile, AccessMode, SslMode/SslConfig, SshTunnelConfig,
                              SshAuthMethod, QueryLimits
    model.rs                  DTOs (ServerInfo, SchemaInfo, TableInfo, TableSchema,
                              RowsRequest/RowsPage, ResultSet, QueryRequest/QueryOutcome/…)
    driver.rs                 DatabaseDriver + DbSession traits (async, object-safe),
                              ConnectCredentials { password, ssh_secret };
                              DbSession::execute_script for trusted app-generated scripts
    dialect.rs                SqlDialect + dialect-aware identifier quoting and string
                              literals (PostgreSQL `"..."`, MySQL backticks/backslashes)
    registry.rs               DriverRegistry (DbKind -> Arc<dyn DatabaseDriver>)
    secrets.rs                SecretStore trait (DB password + separate SSH secret),
                              MemorySecretStore, KeyringStore (feature `keyring`)
    sql_guard/lexer.rs        dialect-aware SQL lexer (PostgreSQL + MySQL/MariaDB)
    sql_guard/mod.rs          split_statements, classify, detect_dangers, check_read_only, Danger
                              (plus *_with dialect variants)
    sort_sql.rs               ORDER BY analysis and rewriting for sortable SQL results
    ident.rs                  quote_ident (rejects NUL), escape_like
    export.rs                 ExportFormat + streaming CSV/JSON ExportWriter
    postgres/mod.rs           PgDriver, PgSession (init, query execution, cancel, export, SSH)
    postgres/tls.rs           rustls (ring) connector per SslMode
    postgres/introspect.rs    pg_catalog queries (bound parameters only)
    mysql/mod.rs              MySqlDriver, MySqlSession (MySQL 8+/MariaDB 10.5+; query,
                              cancel via KILL QUERY, export, SSH forwarder, rustls TLS)
    mysql/introspect.rs       information_schema queries; system schemas
    mysql/types.rs            MySQL type mapping / decoding
    ssh/known_hosts.rs        app-owned TOFU known_hosts file (SHA256 mismatch error)
    ssh/tunnel.rs             SshTunnel: russh (ring only), password / private key, direct-tcpip
  tests/postgres_it.rs        PostgreSQL integration tests (skipped without password env var)
  tests/mysql_it.rs           MySQL/MariaDB integration tests (skipped without password env var)
crates/app-core/              package nullpunkt-app-core, lib app_core
  src/
    lib.rs                    #![forbid(unsafe_code)], APP_IDENTIFIER, config_dir, logging, shutdown
    state.rs                  core AppState: DriverRegistry, ProfileStore, SecretStore,
                              live sessions, QueryLimits, backup state
    profiles.rs               ProfileStore: atomic, secret-free profiles.json
    service.rs                all service logic over &AppState (UI-independent, testable)
    dto.rs                    UI DTOs (AppInfo, SessionInfo, PasswordUpdate, ExportResult,
                              McpStatus/McpProposal/McpActivity/…)
    error.rs                  CommandError -> DbErrorDto-shaped serialization
    sink.rs                   streaming FileSink (bounded channel + writer thread)
    debug_seed.rs             native "seed test data" port of scripts/seed-test-db.ps1
    mcp/                      MCP integration (see below)
    backup/                   PostgreSQL backup & restore (see below)
crates/app/                   package nullpunkt, lib nullpunkt_app, bin nullpunkt
  Cargo.toml
  build.rs                    Windows icon + version resource via embed-resource (rc.exe);
                              compiles the i18n catalogs via rune-i18n
  rune.toml                   Rune dev/bundle config (Nullpunkt, app.nullpunkt.client, icons)
  assets/                     PNG sizes, icon.ico, icon.icns (from /app_icon.png), nullpunkt.rc
  i18n/                       locales.json + <layer>/{en,de}.json catalogs (common, errors,
                              shell, manager, settings, backup, grid, sql)
  src/
    main.rs                   #![forbid(unsafe_code)], windows_subsystem, `--mcp` dispatch, run()
    lib.rs                    AppSpec, scenes, App hooks, cold-start trace, run()
    i18n.rs                   language choice and startup language, t!/tf!/tn!/tkey! macros
    i18n/errors.rs            translates core error messages to the `errors` layer at display time
    i18n_tests.rs             i18n unit tests
    bridge.rs                 Tokio runtime + Rune Latest slots + Waker bridge
    state.rs                  AppState (UI), poll_state, global key capture, session actions
    explorer.rs               per-session schema/table explorer state + cached filtering
    tabs.rs                   document tabs per session
    manager.rs                connection manager / profile form state machine
    data.rs                   Data + Structure tab state, paging, off-thread formatting
    grid.rs                   pure grid helpers (layout, navigation, cell display)
    grid_prefs.rs             per-table grid display prefs (grid.json)
    result_grid.rs            SQL result grid + inspector state
    sql.rs                    pure SQL helpers (quote, error position, danger labels)
    sql_tab.rs                SQL tab state machine, execution, export, proposals
    settings.rs               Settings dialog state machine
    backup.rs                 Backup/restore dialog state machine
    mcp.rs                    MCP UI state, event bridge, activity/proposals
    palette.rs                command palette model
    prefs.rs                  ui.json persistence
    workspace.rs              workspace.json persistence (last open sessions/tabs + restore)
    theme.rs                  ThemeMode resolution
    tokens.rs                 derived layout/colour tokens, small vector icons and database logos
    limits.rs                 query limit defaults/clamp/validation
    crash.rs                  process panic hook + crash.log
    updates.rs                Windows self-update backend (rune-update) + UpdateStatus
    test_support.rs           deterministic demo state and scenes
    ui/                       Rune views: titlebar, sidebar, panel, tabs, dialogs, status bar
docs/ARCHITECTURE.md          this document
scripts/seed-test-db.ps1      manual PostgreSQL test fixture script
scripts/release.ps1           version bump, bundle, signed latest.json, tag + GitHub release
```

The dependency graph is strictly one-way: `db-core` → `app-core` → `app`.
`db-core` and `app-core` have no Rune or UI dependency and are unit-testable in
isolation.

## Traits

`DatabaseDriver` is a session factory: `connect(profile, Option<&SecretString>)`
and a default `test_connection` (connect → `server_info` → disconnect).
`DbSession` is one live connection; every method takes `&self`, so a session is
shared as `Arc<dyn DbSession>` and `cancel_query()` can run from another task
while `execute_query()` / `get_rows()` awaits. `export_query` writes to a
synchronous `std::io::Write + Send` sink (the csv crate and file writers are
synchronous); drivers stream row by row and never buffer the full result.
`execute_script` is the trusted-script escape hatch used only by
`debug_seed`: it bypasses the user-SQL guardrails, is refused on read-only
sessions and never accepts user input.

All DTOs are `Serialize + Deserialize + Clone + Debug` with `camelCase` fields.
Cells travel as `Option<String>` (`None` = SQL `NULL`); truncation is
UTF-8 char-boundary safe and reported in `ResultSet::truncated_cells`.
`DbError` serializes as the flat `DbErrorDto`.

## Security model

### Profiles never contain secrets

`ConnectionProfile` has no password field. Passwords live in a
`secrecy::SecretString` passed separately to `connect()` and are exposed only
while building a `tokio_postgres::Config` programmatically (never via a URL).
Errors, logs and `Debug` output never contain passwords or connection strings.

### Read-only is the default — enforced in layers

`ConnectionProfile::read_only` defaults to `true`, also when omitted during
deserialization. A read-only session has two independent layers:

1. **Database-enforced**: PostgreSQL init runs
   `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` and
   `SET default_transaction_read_only = on`, so the server rejects writes —
   including writes hidden in functions (`SELECT writing_fn()` → SQLSTATE 25006).
   Every PostgreSQL session also sets `statement_timeout`,
   `standard_conforming_strings = on` and `client_encoding = 'UTF8'`.
   MySQL/MariaDB sessions run `SET SESSION TRANSACTION READ ONLY` (or `READ
   WRITE` for read-write profiles), `SET NAMES utf8mb4` and the server's
   statement timeout (`max_execution_time` on MySQL, `max_statement_time` on
   MariaDB); the optional database may be empty.
2. **SQL guard before every user query** (`execute_query`, `export_query`):
   `sql_guard::check_read_only` is a deny-by-default allowlist. Only `Read`
   passes: `SELECT` (without top-level `INTO`), `VALUES`, `TABLE`, `SHOW`,
   `EXPLAIN` without `ANALYZE`, and `WITH` whose CTE bodies and main statement
   are all reads. `Write`, transaction control (`BEGIN`, `START`, `COMMIT`,
   `ROLLBACK`, `SAVEPOINT`, `PREPARE TRANSACTION`, ...), session configuration
   (`SET`, `RESET`, `DISCARD`, `LOAD`) and everything unknown (`Other`: cursors,
   `PREPARE`/`EXECUTE`, parenthesised statements, ...) fail with
   `DbError::ReadOnlyViolation { statement_index, reason }`. This blocks
   `SET default_transaction_read_only = off`, `BEGIN READ WRITE` and
   `COMMIT; DELETE ...` before they reach the server. The `*_with` variants take
   a `SqlDialect` so the same rules apply with MySQL quoting/comments.

The lexer understands line comments (`--` and MySQL `#`), nested block
comments, `'...'` strings with `''` escapes, `E'...'` strings with backslash
escapes, `"quoted identifiers"`, MySQL backtick identifiers and dollar-quoted
strings (`$$...$$`, `$tag$...$tag$`, not `$1` parameters), and parenthesis
depth, so hidden semicolons or keywords in those constructs never confuse
splitting or classification.

### Read-write guardrails

In read-write mode `execute_query` runs `detect_dangers`: `DROP`, `TRUNCATE`,
and `DELETE` / `UPDATE` without a `WHERE` at the statement's own parenthesis
depth (also inside data-modifying CTEs and `EXPLAIN ANALYZE`). `WHERE` inside
strings, comments or subqueries does not count; `WHERE CURRENT OF` does. If a
danger is found and `confirmed_dangerous` is false, the driver returns
`DbError::ConfirmationRequired { dangers }` **without executing anything**.
`export_query` has no confirmation flag and rejects scripts with dangers in
read-write mode.

### TLS

`SslMode` mirrors libpq: `disable` (plaintext), `prefer`/`require` (encrypt, no
certificate verification), `verify-ca` (verify chain, ignore hostname
mismatch), `verify-full` (verify chain and hostname). `rustls` runs with the
`ring` provider, passed explicitly to every builder (never via the
process-global default). Trust anchors come from `ssl.root_cert_path` (PEM) or
the platform store (`rustls-platform-verifier`).

### Cancellation, limits, exports

* `cancel_query` sends a PostgreSQL `CancelRequest` through `CancelToken` (same
  TLS settings) or runs `KILL QUERY <id>` on a short-lived MySQL connection.
  SQLSTATE 57014 (PostgreSQL) and MySQL/MariaDB error codes 1317/3024/1969 map
  to `Cancelled` when we requested the cancel, otherwise to `Timeout`
  (`statement_timeout`).
* `get_rows` clamps `limit` into `1..=QueryLimits::effective_max_rows()` and
  fetches `limit + 1` rows for `has_more`; `execute_query` caps rows at
  `req.max_rows.unwrap_or(limits.max_rows)`. Both are hard-capped at 100 000;
  `execute_query` drains the stream and discards excess rows so memory stays
  bounded.
* `export_query` streams the first result set that yields rows: CSV (header +
  rows, NULL as empty field) or JSON (streamed array of objects, NULL as `null`).

## Secret storage

`db_core::secrets` defines the `SecretStore` trait (`get/set/delete` keyed by
profile `Uuid`, always `SecretString`, `delete` of a missing entry is `Ok(())`).
Two implementations exist:

* `MemorySecretStore` — always available, used by unit tests / service tests.
* `KeyringStore` — behind the non-default `keyring` feature of
  `nullpunkt-db-core`. Uses `keyring` v3 with **native backends only**:
  `windows-native` (Windows Credential Manager), `apple-native` (Keychain), and
  `linux-native-sync-persistent` (kernel keyring + Secret Service) with
  `crypto-rust` — never `crypto-openssl`, so no OpenSSL enters the tree.
  Service name is `app.nullpunkt.client`, account name is the profile UUID
  string. `keyring::Error::NoEntry` maps to `Ok(None)` / `Ok(())`; other errors
  become `DbError::Internal` with a message that never contains the secret.

### Secrets flow in the desktop app

1. `profile_save(profile, password)` takes `PasswordUpdate`, an internally
   tagged enum `{ "action": "keep" } | { "action": "set", "value": "..." } |
   { "action": "clear" }`. It is `Deserialize`-only, not `Clone`, not
   `Serialize`, and its `Debug` redacts the value. A `"set"` value is moved
   into a `secrecy::SecretString` immediately in `service::profile_save` and
   written to the `SecretStore` inside `spawn_blocking` (keyring access is
   blocking). `profiles.json` never contains a password; the returned
   `ConnectionProfile` has no password field.
2. `session_connect(profile_id)` loads the profile from `ProfileStore`, reads
   the secret from `SecretStore`, and passes `Option<&SecretString>` to
   `DatabaseDriver::connect`. After the session is open, only the connection
   driver holds any credential need; the profile name/id and the
   `Arc<dyn DbSession>` are stored in the session map.
3. `profile_test(profile, password)` uses the explicit password if provided,
   otherwise the stored secret when `profile.id` belongs to a saved profile
   (never for a new/unknown profile id).
4. `profile_delete(id)` disconnects all sessions of that profile, deletes the
   keyring entry, removes the profile and persists.
5. `query_export` streams through `DbSession::export_query`. The native save
   dialog is opened in the app process (Rune's `native-file-dialog` feature);
   file paths stay on the app side. The synchronous sink (`sink.rs::FileSink`)
   hands chunks over a bounded channel to a dedicated writer thread that owns
   the `BufWriter<File>`, so disk I/O never blocks a Tokio worker; on any error
   the partial file is removed.
6. On window close/quit, `AppState::shutdown_now` writes the workspace snapshot
   (`workspace.json`), stops the MCP endpoint and disconnects all open sessions
   (`app_core::shutdown`).

### Logging hygiene

`tracing-subscriber` is configured with `EnvFilter`: `RUST_LOG` if set,
otherwise `info` in release and `info,nullpunkt=debug` in debug builds.
Service transitions log only names, ids, durations and error kinds. SQL text,
row data, command arguments and passwords are never logged. Profile-store
corruption logs only the backup path, never file contents. MCP tool calls log
only the tool name, duration and error kind; the endpoint token, handshake
payloads and SQL are never logged (see "MCP integration → Logging hygiene").

## Profile persistence

`app_core::profiles::ProfileStore` stores profiles as pretty JSON at
`<app_config_dir>/profiles.json`:

```json
{ "version": 1, "profiles": [ /* ConnectionProfile, no secrets */ ] }
```

* Optional `tabLabel` per profile: at most 12 characters, omitted when unset.
* Optional `tabColor` per profile: one of `red`, `orange`, `yellow`, `green`,
  `cyan`, `blue`, `purple`, `pink`, omitted when unset. Unknown values load as
  unset.
  Both fields are additive and do not bump `version`.
* Missing file → empty list.
* Writes are atomic: pretty JSON is written and `sync_all`ed to a
  `NamedTempFile` in the same directory, then atomically persisted over
  `profiles.json`. The in-memory list is updated only after the file write
  succeeds.
* Corrupt JSON or an unknown `version` is never overwritten silently: the file
  is renamed to `profiles.json.corrupt-<unix millis>`, a warning with the
  backup path is logged, and the store starts empty. If the backup rename
  fails, loading returns an error so nothing is overwritten.

The config directory is `dirs::config_dir()/app.nullpunkt.client`
(`%APPDATA%\app.nullpunkt.client` on Windows,
`~/Library/Application Support/app.nullpunkt.client` on macOS,
`~/.config/app.nullpunkt.client` on Linux). `APP_IDENTIFIER` in
`app_core::lib` and the bundle `id` in `crates/app/rune.toml` stay in sync so
existing profiles, MCP settings, backup settings and `ui.json` keep working
across upgrades.

## Native Rune app

### State ownership and crate boundary

`app_core::state::AppState` is the shared, UI-independent core behind an `Arc`:
driver registry, profile store, secret store, live sessions
(`tokio::sync::RwLock<HashMap<Uuid, SessionEntry>>`), query limits and backup
state. Every session command clones the `Arc<dyn DbSession>` out of the map and
drops the lock guard before awaiting the driver, so no map lock is held across
an await and cancellation can run while an execution on the same session is in
flight.

`nullpunkt_app::state::AppState` is the UI-owned state held by Rune's single
window. It holds the core `Arc`, the `McpState`, UI preferences
(`ui.json`/`grid.json`), connection/profile/session lists, the active explorer
plus parked per-session explorers, tabs, per-tab states (Data, Structure, SQL),
dialog stack, settings/backup dialogs, MCP/backup event bridges and the Rune
`Latest` slots. All UI mutations happen on the UI thread inside Rune handlers
or `poll`.

### Async bridge (`crates/app/src/bridge.rs`)

Rune's UI thread must never block on I/O, so every service call goes through a
small bridge:

* **`Latest<T>` slots** — each async request is placed on Rune's worker pool
  through `Latest::request`. The closure runs `runtime().block_on(f(input))`
  against one shared multi-thread Tokio runtime (`nullpunkt-io`, lazily built on
  first use so cold startup does not pay for it). When the future completes,
  Rune's waker schedules `poll`; `poll_state` calls `Latest::take` and applies
  the result on the UI thread. A newer request supersedes an older reply, so
  stale answers are dropped automatically (latest-wins).
* **Per-session slots** — `schemas_tasks` and `tables_tasks` are keyed by
  session id so loading session B never supersedes session A's pending answer.
* **`run_latest_sync`** — the few synchronous `app_core` helpers (profile list)
  run on Rune's worker pool without blocking the UI.
* **`spawn`** — detached background futures (starting the MCP endpoint).
* **`block_on`** — used only for graceful shutdown on close/quit.
* **Event sinks** — the MCP event bridge and backup log bridge enqueue into
  memory and invoke the stored `Waker`; `poll` drains them. They never touch UI
  state off-thread.

### UI state and poll model

`state::poll` is registered as `AppSpec::poll`. On each poll/frame it:

1. drains MCP and backup bridges,
2. advances debounced mirror/filter timers and query elapsed timelines,
3. takes landed `Latest` slots for profiles, connect/disconnect, schemas,
   tables, ping, access mode, settings, MCP status/activity, backup tools/jobs,
4. applies them to UI state,
5. returns `true` only when visible state changed (and calls `tx.instant()`
   so the frame commits without a spring delay).

Idle work is zero: when nothing changed and no timer is due, `poll` returns
`false` and the window does not redraw. Query elapsed timers and MCP tab
mirroring are debounced/keyed (`wake_after_key`) and cancelled when the
operation finishes. Periodic session latency pings run only while connected,
at most every 10 s plus on window focus, and produce at most one result-driven
frame per ping.

Other UI model details:

* `Dialogs` is an ordered stack; `Escape` closes only the top-most dialog (or an
  open select inside the connection manager first).
* Keyboard routing starts in `state::on_key_capture` (global shortcuts such as
  `Mod+K`, `Mod+T`, `Mod+W`, `Ctrl+Tab`, `F5`, `/`, `Escape`), then Rune routes
  unhandled keys to focused elements.
* `ui::view` builds the whole tree from `&AppState` each commit. Keyed elements
  preserve focus/identity between commits. `ui::panic_view` is registered with
  `App::recover_panics_with` and renders the fatal error panel with a **Reload
  interface** action (`tx.recover_panic()`); `crash::install_panic_hook` writes
  `crash.log` and logs panics through `tracing`.
* `AppSpec::scenes` registers deterministic demo scenes used by headless
  screenshots and integration tests (`test_support.rs`). Headless tests drive
  the real app through `build_app_with(...).headless_runtime(...)` with injected
  state.

### Shell layout

* **Titlebar** — custom in-window titlebar (44 pt) with sidebar toggle,
  connection manager, command palette, document tab strip (tear-out disabled;
  a tab leads with a connection chip only when the profile has a tab label and
  there is enough room; the chip uses the optional colour, neutral by default),
  an add-SQL-tab button and native caption buttons drawn by Rune.
* **Sidebar** (220–480 pt, default 280, draggable and keyboard resizable) — a
  compact **Connections** header with a status dot and a `+` menu. The menu
  lists saved profiles that are not connected yet (click to connect) plus
  **New connection…** and **Manage connections…**. Below it, one collapsible
  section per open session: header with expand toggle, status dot, database
  logo, profile name and actions menu (disconnect, backup/restore for
  PostgreSQL, manage connections); a connection info line (`user@db · vX`);
  schema selector with refresh and "Show system schemas"; a `/`-focusable table
  filter; and a virtualized relation list sorted tables → partitioned tables →
  views → materialized views → foreign tables, with match-highlight spans and
  optional catalog row estimates plus right-aligned on-disk table sizes (two
  independent Appearance toggles: row count on by default, size off by
  default). Row hover/accessible descriptions always include the known row
  estimate and size. Focusing a section makes its session active. Right-clicking a table row opens a
  menu with "Copy name" and "Copy qualified name" (`schema.name`). The filter
  highlight maps case-insensitive matches back to original UTF-8 byte offsets,
  so non-ASCII case folding (for example `İ` or `ẞ`) cannot shift or split a
  highlight.
* **Content panel** — inset rounded panel showing the active tab (Data,
  Structure or SQL) or the welcome view. Only the active tab's subtree is
  mounted; per-tab state remains in `AppState` (`data_tabs`, `structure_tabs`,
  `sql_tabs`) so switching tabs preserves pages, selections, results and editor
  text.
* **Status bar** (26 pt) — session button with the database logo (opens manager), read-only/read-write
  badge, server version, latency dot + ms (`— ms` when idle; < 50 ms success,
  < 200 ms warning, else danger), last query/page elapsed, rows in view, MCP
  indicator when enabled, app version, settings gear and theme cycle button.
  Unseen MCP proposals show a dot on tabs; exposed profiles get an MCP badge in
  the profile list.

### Theming and preferences

Themes come from `rune_theme_opencode::kit(dark)` (OpenCode design tokens),
rebuilt per commit from the resolved theme. `ThemeMode` (`System` | `Dark` |
`Light`) defaults to `System`; `ThemeMode::resolve(cx.system_dark())` resolves
System live from the OS on every view, and `tx.set_color_scheme(...)` informs
native chrome so caption buttons match the resolved mode. The status bar button
cycles System → Dark → Light.

`tokens.rs` derives `Tokens` (chrome/panel/border/text/accent/danger/success/
warning colours, radii, micro/table/numeric text styles) from the kit, so light
and dark stay consistent and no palette values are hard-coded in views. Fonts
are bundled through `rune_theme_opencode::FONTS` / `FAMILIES` (Inter UI,
monospace numeric/table/SQL).

Non-sensitive preferences live in `<config>/ui.json` (`prefs.rs`: theme,
language, sidebar width/collapse, system schemas toggle, sidebar row-count/table-size
switches, SQL split ratio, last schema per profile, last saved query limits,
and the `restoreSession` switch, on by default) and `<config>/grid.json`
(`grid_prefs.rs`: per-table grid display preferences). Writes are atomic and
best-effort; missing or invalid files fall back to defaults.

The last open workspace is saved to `<config>/workspace.json` (`workspace.rs`):
an ordered list of sessions keyed by profile id, each with its tabs in strip
order (`data`/`structure` table refs and titles, or `sql` titles and editor
text) and active tab index, plus the active profile id. Row counts, live stats
and query results are not persisted. The snapshot is written on shutdown (before
the core disconnects sessions) and debounced (at most about once per second)
whenever tabs or the active session/tab change. On startup, when
`restoreSession` is enabled or the one-shot `restoreOnNextStart` flag is set
(written before an update restart, see "Self-update"), and the app is not in
demo mode, profiles are loaded first, then the saved connections are reconnected
one at a time (manual connects pause the queue) and their tabs are recreated;
failed or deleted profiles are skipped, and the snapshot is still saved while
the setting is off so re-enabling it restores the latest workspace.

### Data grid, Data and Structure tabs

The Data tab toolbar has quick filter (debounced), paging controls/page size,
sort, refresh, open query in SQL editor, export and row/count feedback. The
grid is built with Rune primitives:

* **Row virtualization** — `El::virtual_rows` mounts only visible rows plus
  overscan, so a 100,000-row × 30-column page keeps a small element tree.
  Column layout uses fixed/estimated widths with horizontal scrolling; cells
  display a clipped preview and keep the full value in memory.
* **Data model** — `data.rs` holds `GridPage` (columns, row cells, row count,
  has_more), selection and cell inspector state. Page results and structure
  schemas are fetched off the UI thread through `Latest`; formatting/large-page
  preparation runs on Rune's worker pool rather than in `view`.
* **Interaction** — keyboard navigation (arrows, PageUp/PageDown, Home/End,
  Ctrl+Home/End), cell selection, Enter/double-click cell inspector, copy full
  value with `Mod+C`, copied-toast expiry through `poll`. Paging/sorting/filter
  updates go through `service::table_rows`; the request limit is clamped by
  `QueryLimits`.
* **Open query** — `data_open_query` opens a new SQL tab with the applied
  filter, sort and page as runnable SQL, without running it.
  `db_core::editor_rows_sql` shares its filter and order clauses with the
  drivers' row fetch, so the two cannot drift.
* **Structure tab** — relation header plus columns (types, nullability,
  defaults), primary key, indexes and foreign keys; FK targets can open their
  Structure/Data tab.

### SQL tab, editor and guardrails

Each SQL tab owns a `TextEdit` document, split ratio, run state, result grids
and MCP proposals. `ui::sql_tab` renders:

* syntax-highlighted editor (`rune_kit` code editor / `rune_kit` syntax) using
  the current schema's relation names for completion;
* **memo-isolated editor and results** — `memo(editor_key, editor_version, …)`
  and `memo(results_key, results_version, …)` reuse the retained editor and
  result subtrees while unrelated state (status bar, dialogs, other tabs)
  changes; only an editor edit or result change (or a language switch: both
  versions include the locale) bumps the respective version.
  This keeps 5,000-line documents responsive: typing commits only the editor
  subtree.
* Run (`Mod+Enter` runs the selection if any, else the whole buffer), cancel
  (`Esc` while running), elapsed timer updated at 10 Hz while a query runs,
  multi-statement results as tabs, and CSV/JSON export.
* **Result headers** — PK/FK and type metadata come from
  `DbSession::column_sources` after the result is shown; columns without a known
  source stay plain. A header click rewrites the `ORDER BY` of that statement in
  the editor (`db_core::toggle_statement_sort`) and re-runs only that statement
  through `DbSession::execute_read`, which the database enforces as read-only.
* Guardrails are backend-enforced: read-only sessions reject non-reads; writes
  on read-write sessions with a detected danger open the confirmation dialog
  (`SqlDanger`), showing the danger badges before execution; backend errors are
  rendered in an error box with position mapping.
* The MCP proposal panel (when proposals exist) shows classification/danger
  badges and Insert/Run-it-yourself actions; proposals are never auto-executed.

### Settings, backup, connection manager, palette

* **Settings dialog** — section navigation (Appearance, Query limits, Grid,
  MCP, Backup tools, and Debug in debug builds only), theme and language
  choice, query limit fields with
  clamping and validation, per-session statement timeout, MCP enable/disable
  (with confirmation), exposed profile switches, config snippet copy,
  disconnect clients, activity refresh, and backup tool directory
  configuration. Changes save through service calls and persist in `ui.json` /
  backend state as appropriate. The `cfg(debug_assertions)`-gated Debug section
  seeds a saved PostgreSQL or MySQL/MariaDB connection through
  `app_core::debug_seed` (schema/database, rows with presets, optional drop,
  confirmation dialog, result counts), shows a deterministic success in demo
  mode, and refreshes open explorers for the seeded profile; release builds
  compile the variant, state, task and views out entirely.
* **Backup/restore dialog** — form tabs (Backup, Restore), tool status,
  format/compression options, picked-file tokens, running job progress, live
  log with bottom-follow until scrolled up, cancel, and restore confirmation.
* **Connection manager** — profile list with search and MCP badges, profile
  form (name, optional tab label of at most 12 characters with an optional
  colour, kind, host, port, database — optional for MySQL/MariaDB — user
  defaulting to `postgres` or `root`, password update, SSL mode/root cert,
  timeouts, SSH tunnel settings, read-only switch with confirmation),
  Test/Save/Delete/Connect, inline error details and unsaved-change discard
  confirmation.
* **Command palette** (`Mod+K`) — searches tables/views and actions (new SQL
  tab, settings, connection manager, theme, refresh, disconnect, connect
  profile, switch session, open table, SQL run/cancel/export, backup/restore
  for PostgreSQL sessions only) with arrow navigation and Enter to run.
* **Welcome view** — pitch/shortcuts, New SQL tab and Connections actions.

### Accessibility and keyboard navigation

Controls are built from `rune_kit` (accessible buttons, selects, menus, dialogs,
tabs, checkboxes, switches) and custom elements set `.role`, `.label`,
`.description`, `.help`, `.focusable`, `.focus_selected`, `.a11y_hidden` where
appropriate. The titlebar/sidebar/status bar follow Rune's key-routing order;
list rows support arrows/Home/End/Enter/Shift+Enter, `/` focuses the filter, and
dialogs trap focus and restore it on close. Rune's accessibility bridge exposes
the semantic tree on each platform.

## Self-update

Windows builds self-update in-app through Rune's `rune-update` crate (pinned to
the same git revision as the other Rune crates; features `in-app`, `net`,
`ed25519`, `tar-zst`, `win-install`; `rune-http` uses Schannel on Windows, so no
OpenSSL/aws-lc enters the dependency tree).

* **Feed** — `GitHubReleasesFeed::latest_download("PaulHarrer", "nullpunkt")`
  reads `https://github.com/PaulHarrer/nullpunkt/releases/latest/download/latest.json`
  on the `stable` channel. The `schema: 1` manifest lists relative asset URLs;
  in-app staging uses the `windows-x86_64` target (the `win-zip` artifact) and
  the `windows-x64-setup`/`windows-x86_64-setup` target is the manual fallback.
* **Signing key** — `NULLPUNKT_UPDATE_PUBKEY` (standard base64 of the 32-byte
  Ed25519 public key) is read at compile time via `option_env!`. Release builds
  must be compiled with it set; the secret seed is never stored in the repo and
  is only passed to `rune-update-sign` from CI secrets/environment
  (`--key-env`). Manifest signatures are `SignatureMode::Required` with
  monotonic `sequence` enforcement.
* **Disabled conditions** — no network I/O and the updater stays `Idle` on
  non-Windows targets, debug builds (`cfg(debug_assertions)`), headless/scene/
  test runs (`rune::is_headless()`, demo mode), when `NULLPUNKT_UPDATE_PUBKEY`
  is missing/empty/invalid, and when the install is not owned: `WindowsPlatform`
  disables MSIX/package-managed installs, and the app pre-checks the Windows
  `win-setup` ownership receipt (`install.json` matching the `Nullpunkt`
  `ProductSpec`, or the `HKCU\...\Uninstall\app.nullpunkt.client` entry), so
  `target\release` and portable `win-zip`/`win-dir` folders never self-update.
* **Flow** — `main` calls `updates::run_installer_if_asked()` (the
  `win-setup`/`--install-windows`/`--uninstall` CLI hook, which also keeps
  `win_install::cli::WIN_INSTALL_MARKER` in the binary so `rune bundle
  --format win-setup` accepts it and installed copies get `install.json` +
  the Apps & features entry) and `rune_update::windows::run_if_asked_with(...)`
  at the very top (before `--mcp` and Rune); the latter runs the out-of-process
  `--apply-update` supervisor, which waits for the app to exit, swaps the
  install folder and relaunches the replacement. In the app, `App::on_ready`
  attaches the `AppHandle` and `begin_startup` starts `UpdaterService` off the
  UI thread (store and helper files in `<config>/updates/`): it checks ~10 s
  after startup and then hourly, downloads and verifies in the background. As
  part of staging the updater prewarms the new executable by running it with
  `--version`; `main` handles that first argument by printing the banner
  (`nullpunkt <version> (stable)`) and exiting without a window, and the swap
  itself happens only after the user clicks Update. It then exposes
  `UpdateStatus` (`Idle`, `Checking`, `Downloading`, `Ready`,
  `Installing`, `Error`) on `AppState`. `AppState::restart_to_update(tx)`
  calls `UpdaterService::install()`, which requests quit consent through
  `AppHandle::request_quit_then(QuitReason::Update, ..)` and
  `App::on_quit_request_with_reason` (always approved; no dirty-document
  prompt); on success the service hands off, the app sets the tab-restore flag
  and calls `Tx::quit()` (`Tx::relaunch()` if the platform relaunches, which
  Windows does not). Errors return to `UpdateStatus::Error` and cancel quit.
  `shutdown_now` calls `Updater::on_quit()` → `UpdaterService::quitting()`.
* **Titlebar button** — `ui/titlebar.rs` adds a trailing `WindowTitlebar`
  child (`update-button`) only while `UpdateStatus::Ready` (blue
  `k.c.bg_accent` filled button, download icon, visible label "Update",
  accessible label/help "Restart to install vX.Y.Z", click →
  `restart_to_update`) or `UpdateStatus::Installing` (disabled,
  "Restarting…"). `WindowTitlebar::from_insets` reserves
  `Cx::chrome_insets().trailing`, so the button sits directly left of the
  native caption buttons and the document tab strip shrinks to its reduced
  viewport width. Demo scenes `update-ready-dark` / `update-ready-light` seed
  `Ready { version: "0.2.0" }` for snapshots.
* **Tabs after update restart** — the handoff sets the one-shot
  `restoreOnNextStart: true` field in `workspace.json` (omitted when false;
  file version unchanged), saves the snapshot, and the next launch restores the
  saved tabs even when `restoreSession` is off (same restore code path), then
  clears and persists the flag. Demo mode never restores.
* **Releasing** — `scripts/release.ps1 -Version x.y.z` (with `-DryRun` to
  preview) checks the clean tree, bumps `Cargo.toml` and
  `crates/app/assets/nullpunkt.rc`, requires `NULLPUNKT_UPDATE_PUBKEY` and
  `NULLPUNKT_UPDATE_SEED`, runs `rune bundle`, signs `latest.json` with
  `rune-update-sign manifest --from-bundle ...@https://github.com/PaulHarrer/nullpunkt/releases/download/v<ver>`
  using sequence `major*1000000 + minor*1000 + patch`, then commits the
  version bump when the files changed (skipped if the version is already
  current), tags `v<ver>` and runs `gh release create` with `latest.json`, the
  win-zip and the setup exe. The repo and its Releases must be public for the unauthenticated
  `releases/latest/download/latest.json` feed. Key generation (`rune-update-sign
  keygen`) and secret storage are documented in README "Updates".

## Performance design

* **Startup** — `run()` first reads the saved language from `ui.json` and calls
  `i18n::init` with it, before anything produces text (see "Adding a string /
  adding a language").
  `CpuFirst::Auto` opens the window on Rune's CPU painter and
  hands over to the GPU in the background; `PrewarmEffects::ALL` compiles effect
  pipelines after the first present. Non-visual state loading (config dir
  probe, profile store, MCP settings) runs on Rune's prewarm worker via
  `App::init_send` overlapping the event-loop build. Everything else
  non-visual — profile list, query limits, MCP endpoint startup, update check —
  runs in `App::on_ready` after frame 1, with `tx.instant()` delivering results
  without animated transitions. Cold-start marks can be recorded with
  `NULLPUNKT_LAUNCH_TRACE`.
* **Virtualized grid** — `El::virtual_rows` (only visible rows + overscan),
  cached page data, no view rebuild while scrolling, and off-thread page
  formatting. The release benchmark (`tests/data_bench.rs`) scrolls 100,000 × 30
  and asserts p95 frame time < 8 ms.
* **Latest slots** — latest-wins async results coalesce rapid requests (typing
  filters, paging, schema refresh) and stale answers never commit.
* **Memo-isolated editor** — the SQL editor and result subtrees are keyed memo
  regions; unrelated commits (status bar, palette, other tabs) reuse them, and
  typing only updates the editor subtree. The SQL benchmark (`tests/sql_bench.rs`)
  types into a 5,000-line buffer and asserts p95 keystroke frame < 4 ms.
* **Cached pure selectors** — the explorer's filter result is a
  `Selector<Vec<usize>>` tracking the table list and filter key, so hover,
  dialogs and unrelated commits reuse the cached row index list instead of
  rescanning tables.
* **Idle** — `poll` returns `false` and schedules nothing when nothing changed;
  timers are keyed and cancelled on completion, and resting windows do not
  redraw. Verified with Rune's `--until-idle`/trace tooling and headless tests.

## MCP integration

The MCP (Model Context Protocol) integration lets MCP clients (Claude Desktop,
Claude Code, Codex, Grok Build, OpenCode, …) inspect exposed connections and
run read-only SQL against the
running Nullpunkt app. MCP is **disabled by default**; every profile must be
exposed individually, and writes/DDL are never executed by an MCP client —
they can only be proposed to the user's window for manual review.

### Architecture and transport

There is no HTTP server. The running app is the MCP JSON-RPC server; an MCP
client spawns a thin stdio bridge that relays newline-delimited JSON lines to
the app over loopback TCP:

```
MCP client ──stdio──▶ nullpunkt --mcp (bridge.rs) ──TCP 127.0.0.1:<port>──▶ running app
                                                                                (endpoint.rs + protocol.rs + tools.rs)
```

* `main.rs` checks its arguments for `--mcp` and calls `mcp::bridge::run()`
  directly before Rune or logging start. The bridge never initializes the GUI
  and never writes diagnostics to stdout (stdout is reserved for MCP; diagnostics
  go to stderr). On Windows the release binary uses
  `windows_subsystem = "windows"`, but inherited stdio pipes still work.
* The bridge reads `<config_dir>/mcp-endpoint.json`, connects to
  `127.0.0.1:<port>`, performs the `hello`/`welcome` handshake and relays lines
  in both directions (8 MiB cap per line; exit 0 on a clean close, 1 on a
  protocol error). Connect + handshake are bounded by a 5 s timeout.
* If the app is not running, MCP is disabled, the endpoint file is
  missing/invalid or the handshake fails, the bridge prints the reason to
  stderr and answers the first JSON-RPC request with an `id` with error
  `-32000` (`"Nullpunkt is not running or MCP is disabled. Open Nullpunkt →
  Settings → MCP and enable it."`), then exits 1.
* In the app, `McpState` owns the settings store, endpoint runtime, dedicated
  MCP database sessions, mirrored editor tabs, the UI event sink and the
  activity ring buffer. `endpoint.rs` binds a `TcpListener` on `127.0.0.1:0`
  (OS-assigned port, loopback only, never `0.0.0.0`). Each accepted connection
  must complete the handshake (`{"type":"hello","version":1,"token":"..."}`
  within 5 s → server replies `{"type":"welcome","version":1}`), after which
  both directions carry one MCP JSON-RPC 2.0 message per line. Responses are
  queued on a bounded channel (64 lines) and written by one writer task per
  connection.
* The MCP protocol is hand-rolled in `protocol.rs` (no MCP SDK crate) and
  implements `initialize`, `ping`, `tools/list` and `tools/call` (plus
  `notifications/initialized` and `notifications/cancelled`, answered `{}`
  when they carry an id). Supported protocol versions are `2025-06-18`,
  `2025-03-26` and `2024-11-05`; `initialize` echoes a requested supported
  version and otherwise falls back to `2025-06-18`. It advertises
  `serverInfo.name = "nullpunkt"`, the crate version, `tools.listChanged =
  false` and an `instructions` string steering clients to `run_readonly_query`
  and `propose_query`. Messages without an `id` are notifications and never
  produce a response (a `tools/call` notification executes nothing). Batches
  are rejected with `-32600`, malformed JSON with `-32700` (`id: null`),
  unknown methods with `-32601` and invalid params with `-32602`. Tool-level
  failures are returned as text tool results with `isError: true`, not as
  JSON-RPC errors.
* Tool results are a single `text` content block containing serialized JSON
  (or a human-readable error message).
* UI events (`McpUiEvent::{Proposal, Activity, Status}`) are delivered through
  `AppDispatch` (`mcp/host.rs`) to the UI bridge (`crates/app/src/mcp.rs`),
  which stores them behind a mutex and wakes the window; `poll` drains them on
  the UI thread. Unit tests use an in-memory `McpUiSink`.

### Authentication and endpoint file

Settings are stored as pretty JSON at `<app_config_dir>/mcp.json` by
`McpSettingsStore`:

```json
{ "version": 1, "enabled": false, "exposedProfileIds": [] }
```

* Missing file → defaults (disabled, no exposed profiles). Writes are atomic
  (`NamedTempFile` in the same directory, `sync_all`, persist); the in-memory
  state changes only after the file write succeeds. Corrupt JSON or an
  unknown `version` is renamed to `mcp.json.corrupt-<unix millis>` (only the
  backup path is logged) and the store restarts at the disabled defaults; if
  the rename fails, loading errors so nothing is overwritten.

While enabled, the app writes `<app_config_dir>/mcp-endpoint.json`:

```json
{ "version": 1, "port": 54321, "token": "<64 lowercase hex chars>", "pid": 12345 }
```

* The port is the OS-assigned loopback port. The token is 32 random bytes
  from `getrandom` (256 bits), hex-encoded to 64 characters. `EndpointFile`'s
  `Debug` redacts the token; `status()`/`McpStatus` and errors never include
  it, and `EndpointFile::read` rejects wrong versions, `port == 0` or an
  empty token without echoing file contents.
* The file is written atomically (temp file in the same directory,
  `sync_all`, persist). On Unix the temp file is set to mode `0600` before
  persisting; on Windows it lives under `%APPDATA%\app.nullpunkt.client`,
  which is already restricted to the current user.
* The token (and port) is regenerated on every enable and removed together
  with the file on disable, on app exit, and at startup when MCP is disabled
  (stale file cleanup). `disconnect_clients` rotates the token for the
  running listener: it rewrites the endpoint file atomically, swaps the
  in-memory token, then aborts all authenticated connections; new
  connections must present the new token.
* Handshake authentication compares the presented token with the current
  token (read at comparison time, so a rotation cannot be raced by a
  connection accepted just before it) using a constant-time byte comparison
  (length check + XOR fold). Errors sent on the wire are generic
  (`"authentication failed"`, `"handshake failed"`, `"handshake timed out"`,
  `"too many connections"`) and never echo the token. Admission (max 4
  authenticated clients) happens after authentication succeeds and before
  `welcome`; the connected-client counter decrements on drop (including task
  abort) and emits a status event.
* The bridge resolves the endpoint file through `app_core::config_dir()`, the
  same `app.nullpunkt.client` directory the app uses.

### Threat model

Protected:

* **Other local OS users** — the endpoint token lives in a user-only file
  (0600 on Unix; `%APPDATA%` per-user profile on Windows), is 256 bits of
  randomness, is compared in constant time and is never logged. Loopback TCP
  is reachable by other local processes, but without the token they cannot
  authenticate; unauthenticated connections are dropped after a generic
  error.
* **Browsers, web pages and DNS rebinding** — the protocol is raw
  newline-delimited JSON with a custom `hello`/`welcome` handshake over TCP,
  not HTTP. There is no HTTP endpoint for a browser or DNS-rebinding page to
  address, browsers cannot open raw TCP sockets to localhost, and even a raw
  TCP client still needs the bearer token.
* **Remote hosts** — the listener binds `127.0.0.1` only, so it is not
  reachable from the network; the bridge only connects to loopback.
* **Unexposed profiles and credentials** — tools only see profiles listed in
  `exposedProfileIds`. Unknown and non-exposed connection ids (and malformed
  ids) return the same generic `connection not found or not enabled for
  MCP` error before any session is opened. `list_connections` never returns
  host, username or password; database credentials are read from the OS
  keyring inside the backend and never sent over MCP.
* **Accidental destructive SQL from the model** — `run_readonly_query`
  rejects non-read-only SQL before touching a session, MCP sessions are
  forced read-only both in SQL guard and in the database session, and
  `propose_query` never executes anything.

Not protected:

* **Malware or code running as the same OS user** — it can read
  `mcp-endpoint.json` (and `mcp.json`), connect with the token and inspect
  process memory; this is the same trust boundary as OS keyring access and
  the app's own config/session files.
* **What the database user can read** — an exposed connection lets the MCP
  client read whatever that connection's database user can read via
  read-only SQL. Expose only profiles whose data may be read by the MCP
  client.
* **What the user does with a proposal** — a proposal is only handed to the
  UI. Once the user inserts and runs it, the normal guardrails apply
  (`execute_query` read-only check and the danger confirmation dialog for
  writes on a read-write profile); the user remains responsible for
  confirming them.

### Read-only enforcement

MCP never uses GUI sessions and never relies on the profile's `read_only`
setting:

1. **Explicit pre-check** — `run_readonly_query` calls
   `db_core::check_read_only(&sql)` first, before resolving or opening any
   session. A write, transaction/session control or unknown statement fails
   with `"Rejected: statement N is not read-only (reason)..."` and the
   client is told to use `propose_query`; no connection is made. Only
   scripts where every statement is `Read` pass.
2. **Dedicated forced-read-only sessions** — on demand `ensure_session`
   clones the profile with `read_only = true` and
   `statement_timeout_ms = if 0 { 60_000 } else { min(ms, 60_000) }`, loads
   the secret from the keyring and connects through the normal driver. The
   driver's init still runs `SET SESSION CHARACTERISTICS AS TRANSACTION READ
   ONLY` / `default_transaction_read_only = on` (database-enforced, blocks
   writes even inside functions), and `execute_query` runs
   `sql_guard::check_read_only` again with `confirmed_dangerous: false`.
3. **Caps** — every query runs with `max_rows` clamped to `1..=1000`
   (default 100) and `max_cell_chars = 2000`; the serialized tool result is
   capped at 512 KiB by dropping trailing rows and setting
   `outputTruncated: true`/`hasMore: true`.

Sessions are cached per profile in `McpState` (separate from the GUI's
`AppState.sessions` map), one connection per profile; concurrent first
calls race safely (`insert_session_if_absent` disconnects the duplicate). A
`Connection`/`Tls` error invalidates the cached session so the next call
reconnects. Cached sessions are dropped and disconnected on un-expose,
profile save (connection parameters may have changed), profile deletion,
disable and app exit.

### Proposals flow

`propose_query` lets the MCP client hand **any** SQL (including
`INSERT`/`UPDATE`/`DELETE`/DDL) to the user's window; the backend never
executes it (the test asserts no query was sent to the driver).

1. Arguments: `sql` (non-empty, ≤ 256 KiB) plus optional `title` (≤ 120
   chars) and `explanation` (≤ 4000 chars), and exactly one target: `tabId`
   (a mirrored SQL tab whose GUI session's profile is exposed) or
   `connectionId` (an exposed profile with an open GUI session, minting a new
   SQL tab). Otherwise the call fails before anything is emitted
   (`connection not found or not enabled for MCP`, `Tab not found or not
   enabled for MCP`, or `No open Nullpunkt session for this connection. Ask
   the user to connect to it in Nullpunkt first.`).
2. It classifies the SQL with the same lexer/guard helpers (`read` if every
   statement is `Read` and the script is non-empty, `write` if any statement
   is `Write`, else `other`) and attaches `detect_dangers` results
   (`DROP`, `TRUNCATE`, `DELETE`/`UPDATE` without `WHERE`) as danger badges.
3. If no UI sink is registered it returns `"Nullpunkt UI is not ready"`.
   Otherwise it emits `McpUiEvent::Proposal { proposal }` with a fresh
   `proposalId`, `tabId`/`sessionId`/`openNewTab`, optional title and
   explanation, `sql`, `classification`, `dangers` and `createdAt`, and
   replies `{ "proposalId": ..., "delivered": true, "note": "The query was
   shown to the user in Nullpunkt. It has NOT been executed." }`.
4. In the UI the proposal appears in a per-SQL-tab "MCP" panel with
   classification and danger badges and actions Insert into editor / Replace
   editor / Copy / Dismiss; tabs with unseen proposals get a dot in the tab
   strip, the status bar shows an MCP indicator, and the profile list shows an
   MCP badge on exposed profiles. Inserting only edits the editor text —
   running is always an explicit user action through `execute_query`, which
   applies the normal read-only check and the danger confirmation dialog.
   Nothing is ever auto-executed or auto-confirmed.

To support `list_editor_tabs`, `get_editor_sql` and `propose_query` by
`tabId`, the UI mirrors its SQL tabs to `McpState` while MCP is enabled
(`poll_mcp` debounces mirror pushes). The backend keeps at most 200 tab
snapshots and truncates each tab's SQL to 1 MiB on a UTF-8 char boundary; the
mirror is memory-only, and the tools filter to tabs whose GUI session still
exists and whose profile is exposed (un-exposed or unknown tabs get a generic
error).

### Tools reference

Every tool returns one text content block; successful outputs are JSON.

| Tool | Inputs | Output | Notes |
|---|---|---|---|
| `list_connections` | none | JSON array of `{ id, name, kind, database, openInApp }` | Exposed profiles only; `id` is the profile UUID; never returns host, user or password |
| `list_schemas` | `connectionId`, `includeSystem?` (default `false`) | JSON `SchemaInfo[]` | Opens/reuses the dedicated read-only MCP session |
| `list_tables` | `connectionId`, `schema` | JSON `TableInfo[]` | Includes tables, views, materialized/partitioned/foreign tables; each entry carries `estimatedRows` and `sizeBytes` (total on-disk size of table + indexes + TOAST, or the sum of all partitions for a partitioned table; `null` for views, foreign tables or when unknown) |
| `describe_table` | `connectionId`, `schema`, `table` | JSON `TableSchema` | Columns, primary key, indexes, foreign keys |
| `run_readonly_query` | `connectionId`, `sql`, `maxRows?` (default 100, clamped 1..=1000) | JSON `{ elapsedMs, statements[], outputTruncated? }` | Read-only pre-check; forced-read-only session; a row statement is `{ type: "rows", columns: [{ name, type }], rows, rowCount, hasMore, truncatedCells }`; a command statement is `{ type: "command", tag, rowsAffected }`; cells cut at 2000 chars; output capped at 512 KiB (trailing rows dropped, `outputTruncated: true`) |
| `list_editor_tabs` | none | JSON array of `{ tabId, title, connectionId, connectionName, sqlLength }` | Only mirrored SQL tabs on exposed connections |
| `get_editor_sql` | `tabId` | JSON `{ tabId, sql }` | Only if the tab is mirrored and its connection is exposed; generic error otherwise |
| `propose_query` | `sql` (≤ 256 KiB), `title?` (≤ 120 chars), `explanation?` (≤ 4000 chars), exactly one of `tabId` / `connectionId` | JSON `{ proposalId, delivered, note }` | Never executes; emits a `Proposal` UI event (see Proposals flow) |

Tools that take a `connectionId` reject missing/non-UUID/non-exposed/unknown
ids with the same `connection not found or not enabled for MCP` error.
Argument type errors and validation failures are returned as `isError: true`
tool results.

### Limits

| Limit | Value |
|---|---|
| Listener bind | `127.0.0.1`, OS-assigned port (`:0`) |
| Token | 256-bit random (32 bytes), 64 hex chars |
| Endpoint file permissions | Unix `0600`; Windows `%APPDATA%` user-only directory |
| Handshake timeout | 5 s server side; 5 s connect + handshake in the bridge |
| Wire line cap | 8 MiB (`MAX_LINE_BYTES`), both directions; bridge reads the `welcome` line with a 4 KiB cap |
| Authenticated clients | 4 concurrent connections |
| In-flight requests | 4 per connection (semaphore); responses written by one writer task via a 64-line queue |
| Supported MCP versions | `2025-06-18` (default), `2025-03-26`, `2024-11-05` |
| `run_readonly_query` rows | default 100, clamped 1..=1000 per statement |
| `run_readonly_query` cell size | 2000 chars |
| `run_readonly_query` output | 512 KiB serialized JSON (trailing rows dropped) |
| MCP statement timeout | capped at 60 000 ms (`0` in the profile becomes 60 000 ms; otherwise the smaller of the profile value and 60 000 ms) |
| `propose_query` sizes | SQL ≤ 256 KiB; title ≤ 120 chars; explanation ≤ 4000 chars |
| Mirrored editor tabs | 200 tabs; SQL ≤ 1 MiB per tab (UTF-8 boundary) |
| Activity ring buffer | 200 entries; stored SQL truncated to 2000 chars |

### Lifecycle

* **Startup** (`App::on_ready` → `begin_startup`): load `mcp.json`. If enabled,
  spawn the endpoint start (`127.0.0.1:0` bind, new token, atomic endpoint
  file, accept loop); a bind/write failure is logged (error kind only) and
  reported through `McpStatus.error` without failing app start. If disabled,
  delete a stale `mcp-endpoint.json`.
* **Enable** (`mcp_set_enabled(true)`): persist `enabled: true`, then bind a
  fresh random port, generate a fresh token and write the endpoint file.
  Enabling an already-listening endpoint is a no-op.
* **Disable** (`mcp_set_enabled(false)`): persist `enabled: false`, stop the
  listener, abort all connections, delete the endpoint file, drop and
  disconnect all dedicated MCP sessions, clear the error.
* **Disconnect clients** (`mcp_disconnect_clients`): rotate the token,
  rewrite the endpoint file, replace the in-memory token, abort all client
  connections (listener stays up; CLIENTS must reconnect with the new token
  from the rewritten file).
* **Profile hooks**: `mcp_set_profile_exposed` persists the exposed id;
  un-exposing drops that profile's MCP session. `profile_save` drops the
  profile's cached MCP session; `profile_delete` drops its session and
  removes its id from `exposedProfileIds`.
* **Broken sessions**: a `Connection` or `Tls` driver error invalidates and
  disconnects the cached MCP session so the next tool call reconnects.
* **Exit** (window close/quit → `shutdown_now`): stop the endpoint and delete
  the endpoint file, then drop and disconnect all MCP sessions (before
  disconnecting GUI sessions).

### Logging hygiene

MCP tool calls log at debug level only the tool name, elapsed milliseconds
and error kind (`toolError` or `none`) — never arguments, SQL or rows. The
endpoint logs only `error_kind` for rejected handshakes, failed accepts and
failed endpoint-file removal. The token is redacted from `EndpointFile`'s
`Debug` output and never appears in `McpStatus`, errors, activity entries or
logs. The activity ring buffer is in-memory UI state only (not persisted and
not logged); it records tool name, connection name, the SQL truncated to
2000 chars, ok/error and the error message for display in Settings → MCP.

## Backup & restore

PostgreSQL backups and restores run in the app core by spawning the external
client tools `pg_dump`, `pg_restore` and `psql`. Nothing is exposed through
the MCP server. Backup/restore is currently **PostgreSQL only**: the UI hides
the sidebar and palette actions for MySQL/MariaDB sessions, refuses to open the
dialog for them, and `validate_backup_profile` rejects non-PostgreSQL profiles
with an `unsupported` error.

### Tool discovery and settings

* `backup/tools.rs` resolves each tool independently in this order:
  (a) the user-configured tools directory, (b) directories on `PATH`,
  (c) well-known install locations — Windows `Program Files\PostgreSQL\*\bin`
  and `Program Files (x86)\PostgreSQL\*\bin`, macOS
  `/Applications/Postgres.app/Contents/Versions/*/bin`, `/opt/homebrew/bin`,
  `/usr/local/bin`, Linux `/usr/lib/postgresql/*/bin`, `/usr/bin`. Versioned
  directories are sorted by numeric prefix, highest first. On Windows the
  `.exe` suffix is required (`tool_exe_name` uses the platform
  `EXE_SUFFIX`). Discovery is a pure function over candidate directories and
  an `exists` predicate (`discover_tools`), unit-tested with `tempfile` dirs.
* Versions come from running `<tool> --version` (no shell) and parsing the
  output (`"pg_dump (PostgreSQL) 16.2"` → `"16.2"`).
* `backup_tools_pick_dir` opens a native folder dialog, requires that the
  folder contains `pg_dump`, persists the path atomically in
  `<app_config_dir>/backup.json` (`{ "version": 1, "toolsDir": null }`, same
  atomic-write and corrupt-file-backup pattern as `profiles.json` /
  `mcp.json`) and returns the refreshed `BackupToolsStatus`.
  `backup_tools_reset_dir` clears it.

### Files, security model and execution

* Native dialogs are opened in the app process (Rune `native-file-dialog`).
  Pick actions store the selected path in `AppState.backup` under a fresh UUID
  token and return only `PickedFile { token, fileName, format, sizeBytes,
  compressed }`; raw paths never cross into UI state. `backup_create` /
  `backup_restore` consume a token of the matching kind (save vs restore) once;
  an invalid, expired or wrong-kind token fails with `invalidInput` and is not
  consumed.
* Supported restore inputs:
  * custom (`PGDMP` magic) and plain SQL, raw or gzip-compressed (single or
    multi-member gzip);
  * pg_dump tar format — a tar archive (`ustar` at offset 257) whose first
    entry is exactly `toc.dat`, raw or gzip-compressed (`.tar.gz`/`.tgz`);
  * pg_dump directory format, picked with `backup_pick_restore_dir` (the
    folder must contain a regular file `toc.dat`; `sizeBytes` is the sum of
    the sizes of regular files directly in the folder, non-recursive).
  Gzip-wrapped custom/tar/plain inputs are flagged `compressed` and
  decompressed into the tool's stdin at restore time; save tokens store
  `compressed = true` when the chosen plain SQL destination will receive
  gzip output. `compressed` is always false for directory-format sources.
  Detection (in `args::classify_backup_prefix`, pure and unit-tested) decodes
  up to 1 KiB (through `flate2::read::MultiGzDecoder` when gzip magic `1f 8b`
  is present) and classifies `PGDMP` → custom, tar header with `toc.dat` →
  tar, otherwise plain SQL. Selecting a folder in the file dialog asks for
  "Choose folder" instead. Zip archives (`PK\x03\x04`), tarballs of directory
  dumps (first entry not `toc.dat`) and corrupt gzip prefixes are rejected
  with `invalidInput`. Backups stay limited to custom and plain:
  `create_backup` refuses tar/directory before consuming the token.
* Backup compression uses `pg_dump`'s own `--compress=N`
  (`BackupOptions.compression`, 0-9; `None` leaves pg_dump's default). Plain
  SQL with a level 1-9 writes a gzip-compressed `.sql.gz` file; custom format
  exposes its internal compression level and keeps `.dump`. `backup_create`
  validates the level is in 0..=9 and rejects a save token whose `compressed`
  flag does not match `format == plain && compression > 0` with `invalidInput`
  (token not consumed). Restore already handles gzip inputs.
* The save dialog default name is `<database>_<YYYYMMDD_HHMM>.dump` (custom)
  or `.sql` (plain), or `.sql.gz` for compressed plain SQL, using a UTC
  timestamp; filters match the format ("Compressed SQL script" / `gz` for
  compressed plain SQL). The restore file dialog filters: "PostgreSQL backup"
  (`dump`/`backup`/`tar`/`gz`/`tgz`/`sql`), "PostgreSQL dump"
  (`dump`/`backup`), "Tar archive" (`tar`), "Compressed (gzip)"
  (`gz`/`tgz`), "SQL script" (`sql`) and all files.
* Connection parameters come from the session's profile and the password from
  the OS keyring (`SecretStore`). The password is passed to the child process
  **only** via the `PGPASSWORD` environment variable — never as a CLI
  argument, never in `build_backup_args` / `build_restore_args` output and
  never logged. `PGPASSFILE` is removed from the child environment.
  `PGSSLMODE` mirrors the profile SSL mode, `PGCONNECT_TIMEOUT` is the connect
  timeout in whole seconds (rounded up, omitted when 0), `PGSSLROOTCERT` is
  set when a root certificate path is configured, and `PGAPPNAME=nullpunkt`.
* Profiles with an enabled `ssh_tunnel` are refused for backup/restore with a
  clear "not supported for SSH-tunneled connections" `unsupported` error (the
  external `pg_dump`/`pg_restore`/`psql` tools are not routed through the
  in-process SSH tunnel). Restore is refused with a `config` error for
  `read_only` profiles (and the token is not consumed); backup is allowed on
  read-only profiles.
* Arguments are built by pure functions and unit-tested:
  * `pg_dump --host <host> --port <port> --username <user> --dbname <db>
    --file <path> --format=c|p --verbose [--schema=<s>...]
    [--schema-only|--data-only] [--no-owner] [--no-privileges]
    [--compress=N]`.
  * custom/tar/directory restore: `pg_restore --host.. --dbname --verbose
    --format=c|t|d [--clean --if-exists] [--no-owner] [--single-transaction]
    [--exit-on-error] [<input>]`. The input path (file, or folder for
    directory format) is the last argument; it is omitted for stdin
    (`RestoreInput::Stdin`). Directory format can never be stdin.
  * plain restore: `psql --host.. --dbname [--file <file>] [-v
    ON_ERROR_STOP=1] [--single-transaction] --no-psqlrc`; `--file` is omitted
    for stdin so `psql` reads the script from stdin. `clean` and `noOwner` do
    not apply and are ignored. Tool choice: plain → `psql`, custom/tar/
    directory → `pg_restore`.
* Tools run with `tokio::process::Command`, `stdout`/`stderr` piped and read
  line-by-line concurrently, `kill_on_drop(true)`, and on Windows
  `creation_flags(CREATE_NO_WINDOW = 0x08000000)`. `stdin` is null normally;
  for gzip-compressed restore sources it is piped and a feeder decompresses
  the file with `flate2::read::MultiGzDecoder` in `spawn_blocking`, sending
  chunks over a bounded channel to an async task writing to the child's stdin
  (closed at EOF). Failure precedence: a nonzero child exit wins (the child
  error is reported; feeder pipe-broken errors are ignored); if the child
  exits 0 but the feeder failed with a non-broken-pipe error (corrupt or
  truncated gzip, read error) the job fails with
  `DbError::Io("failed to decompress backup: ...")`. Lines are streamed
  through the backup event bridge as `BackupEvent::Log { line }` after
  `BackupEvent::Started { jobId }` and before `BackupEvent::Finished`.
  `backup_cancel(jobId)` removes the job's oneshot sender and signals the
  runner to kill the child and abort/stop the stdin feeder; the command then
  fails with `DbError::Cancelled`.
  Nonzero exits fail with `DbError::Internal` carrying the tool name, exit
  status and the last 20 stderr lines. A backup's partial output file is
  deleted on failure and on cancellation. Successful results report `path`,
  `bytes` (backup only), `durationMs` and stderr `warnings`/error lines.

## Seed test data

`app_core::debug_seed` ports `scripts/seed-test-db.ps1` to native Rust for
PostgreSQL and generates the equivalent dataset for MySQL/MariaDB, so the app
can fill the database of a saved connection profile with test tables, view,
enum and rows over its own driver connection (keyring secret, TLS and SSH
tunnel all work; no `psql`/`mysql`). The PowerShell script remains available as
a standalone manual tool for PostgreSQL.

* `SeedOptions { schema, rows, drop }` is validated before anything touches
  the database: the schema must match `^[A-Za-z_][A-Za-z0-9_]*$` and `rows`
  must be in `1..=SEED_MAX_ROWS` (`10_000_000`). `customers` gets
  `max(1, rows / 10)` rows, `products` always 200, `orders` gets `rows`,
  `order_items` 2–3 per order (product ids distinct per order), and
  `all_types` 50 rows with row 50 NULL in every nullable column. For
  MySQL/MariaDB the schema name is a database name and the system databases
  `mysql`, `information_schema`, `performance_schema` and `sys` are rejected
  case-insensitively with `invalidInput`.
* `build_seed_sql(kind, options)` dispatches on `DbKind` (PostgreSQL output is
  byte-for-byte unchanged; the PostgreSQL builder mirrors the PowerShell
  script's placeholder substitutions and single `BEGIN`/`COMMIT`
  transaction). The MySQL/MariaDB template creates
  `CREATE DATABASE IF NOT EXISTS <schema> CHARACTER SET utf8mb4 COLLATE
  utf8mb4_unicode_ci` (`DROP DATABASE IF EXISTS <schema>` with `drop`), five
  `ENGINE=InnoDB DEFAULT CHARSET=utf8mb4` tables, the `order_summary` view and
  inline `COMMENT`s. It is portable across SQL modes: single-quoted literals
  only, no backslash escapes (`CHAR(10)`/`CHAR(9)`/`CHAR(92)` for control
  characters), `CONVERT(X'…' USING utf8mb4)` for Unicode/emoji, `JSON` instead
  of `jsonb`/arrays, `ENUM` inline for `orders.status`, `UNHEX(LEFT(SHA2(…,
  256), 32))` for binary values and SHA2-formatted `CHAR(36)` UUIDs (SHA2
  rather than MD5 because MySQL 9.6 removed the built-in `MD5()`/`SHA1()`
  functions). Row series are cross-joined
  inline decimal-digit derived tables generated in Rust (one digit factor per
  decimal digit of the row count; never recursive CTEs, whose default depth is
  1000) and `order_items` uses a `CROSS JOIN` against a 3-row derived table
  instead of `LATERAL`; every statement is splittable by the MySQL-dialect
  splitter without `DELIMITER` or stored programs. Re-runs without `drop` use
  `SET FOREIGN_KEY_CHECKS=0`, `TRUNCATE TABLE` for each table, then
  `SET FOREIGN_KEY_CHECKS=1`. MySQL/MariaDB DDL commits implicitly, so only the
  INSERTs are wrapped in `START TRANSACTION`/`COMMIT`: a failing run is not
  atomic and can leave created, emptied tables. `build_summary_sql(kind,
  schema)` builds the same `(name, count)` summary query for both dialects.
* `seed_test_data(state, profile_id, options)` loads the saved profile, accepts
  PostgreSQL and MySQL/MariaDB profiles (other kinds fail with `unsupported`),
  refuses read-only profiles with a `config` error, loads the stored database
  password (and the SSH secret only when the tunnel is enabled), and opens a
  fresh dedicated session that is never reused or registered as a UI session.
  It sets `statement_timeout = 0` for the run, calls
  `DbSession::execute_script(build_seed_sql(..))`, reads the counts with a
  normal guarded `execute_query(build_summary_sql(..))`
  (`confirmed_dangerous: false`) and always disconnects afterwards, including
  on errors. It returns `SeedResult { schema, counts, duration_ms }`; only
  profile-id-free debug fields (rows, duration, error kind) are logged and no
  password or connection string is logged or returned.
* In debug builds only, Settings › Debug (`crates/app/src/ui/settings.rs`,
  `crates/app/src/settings.rs`) exposes the "Seed test data" card: it lists
  saved profiles (read-only and unsupported-kind profiles are disabled and
  flagged; PostgreSQL and MySQL/MariaDB are accepted), validates schema/rows in
  the UI (`validate_seed_form` reuses `validate_seed_options`), asks for
  confirmation (with a danger line when Drop is checked; MySQL profiles warn
  that the *database* is dropped, PostgreSQL that the schema is dropped with
  `CASCADE`), runs `seed_test_data` through a `Latest` slot, renders the
  returned `counts`, and refreshes the explorer of any open session for the
  seeded profile. In demo mode it returns a deterministic fake `SeedResult`
  without calling the backend.

## SSH tunnels

* `SshTunnelConfig` (`config.rs`) holds `enabled`, `host`, `port` (default 22),
  `username` and `auth: SshAuthMethod` — internally tagged camelCase
  `{ "type": "password" }` or `{ "type": "privateKey", "keyPath": "..." }`.
  Old profiles with `sshTunnel: null` or the original four-field object still
  deserialize (a missing `auth` means `Password`); the connection form preselects
  the private key for new tunnels. No secret is stored in the
  profile.
* Secrets are split in `SecretStore`: the database password stays at `get` /
  `set` / `delete` (keyring account `<uuid>`), while the SSH password or
  private-key passphrase uses `get_ssh` / `set_ssh` / `delete_ssh` (keyring
  account `<uuid>:ssh`). `DatabaseDriver::connect` / `test_connection` take
  `ConnectCredentials { password, ssh_secret }`; deleting a profile deletes
  both keyring entries.
* `KnownHostsStore` (`ssh/known_hosts.rs`) is an app-owned Trust-On-First-Use
  store over `host:port keytype base64` lines (IPv6 bracketed), written
  atomically via a temp file + rename. Unknown host keys are recorded and
  accepted; matches are accepted; a different key is rejected with
  `DbError::SshHostKeyMismatch { host, port, expected, actual }` carrying the
  expected and actual `SHA256:` fingerprints. `remove(host, port)` forgets an
  entry. `app_core::state::AppState` constructs the file-backed store at
  `<app_config_dir>/known_hosts` and passes it to
  `DriverRegistry::with_known_hosts`; `PgDriver::new(Arc<KnownHostsStore>)` and
  `MySqlDriver::new(Arc<KnownHostsStore>)` are the driver-level configuration
  points.
* `SshTunnel` (`ssh/tunnel.rs`) is built on `russh` 0.66 with default features
  off and the `ring` backend enabled (no OpenSSL, no aws-lc-rs). It supports
  password auth and a private key file (OpenSSH, PEM or PuTTY `.ppk` v2/v3,
  optional passphrase; errors distinguish missing vs wrong passphrase), keeps
  the client handle alive inside the tunnel, opens `direct-tcpip` channels as
  async streams, and disconnects on `close()` and `Drop`. `connect_timeout_ms`
  bounds the SSH TCP connect, handshake and auth.
* `PgDriver` opens the SSH tunnel first when the enabled tunnel is configured,
  opens a channel to the profile's PostgreSQL `host:port` as seen from the SSH
  server, and uses `tokio_postgres::Config::connect_raw` for both plaintext and
  rustls (the rustls connector still uses the profile host for SNI/hostname
  verification). `Connected` / `PgSession` keep the `Arc<SshTunnel>`;
  `cancel_query` opens a fresh channel and calls `CancelToken::cancel_query_raw`;
  `disconnect` and init-failure abort the connection task and close the tunnel.
  A disabled tunnel block behaves exactly like no tunnel. `MySqlDriver` opens
  the same tunnel and binds a loopback-only local TCP forwarder for
  `mysql_async` (which dials TCP sockets only).
* New error kinds serialize like existing ones through `DbErrorDto`:
  `sshConnect`, `sshAuth`, `sshHostKeyMismatch`.

## Known limitations

* `mysql` is supported for queries, schema/data browsing, editing/export and
  SSH tunnels (targeting MySQL 8+ / MariaDB 10.5+); the debug test-data seeder
  supports PostgreSQL and MySQL/MariaDB, while backup/restore remains
  PostgreSQL-only. `sqlite`/`mssql` are empty placeholder features.
* `execute_query` uses the simple query protocol: column `type_name` is `None`
  and command tags are derived from leading keywords plus affected rows
  (`INSERT 0 n`, `UPDATE n`, `CREATE TABLE`, `BEGIN`, ...).
* The splitter is token-based, not a full parser: SQL-standard `BEGIN ATOMIC
  ... END` bodies in `CREATE FUNCTION` may be split at inner semicolons (still
  `Write`; the server rejects broken fragments). Leading-parenthesis queries
  like `(SELECT 1) UNION (SELECT 2)` are `Other` and rejected in read-only mode.
* Result pages are capped by `QueryLimits.max_rows` (hard cap 100,000) and
  cells by `max_cell_chars`; the status bar and Data toolbar show rows in view
  plus the catalog estimate, never an exact total count. The grid display adds a
  separate preview cap (the full value stays available in the inspector).
* SQL results come from the simple query protocol, so `ResultColumn.typeName`
  is null; numeric alignment for SQL results therefore uses value sampling,
  while table pages use catalog type names. Header types of columns taken
  directly from a table are filled in afterwards.
* `execute_query` normalizes a multi-statement script with `";\n"` before
  sending it, so an error position reported for a later statement can drift by
  whitespace differences versus the editor text; single statements and
  selections map exactly.
* The SQL editor's autocompletion knows the selected schema's relation names,
  not columns; completion updates when the table list changes.
* Settings `QueryLimits` are saved in `ui.json` and re-applied with
  `settings_set` on start; the core keeps them in memory, so a start where
  `settings_set` fails falls back to backend defaults. The 24-hour
  statement-timeout cap and 1,000,000 max-cell-chars cap are UI-side.
* The grid has no client-side sorting/search; sorting is a server-side action
  (several columns, prioritized in activation order; in SQL results a trailing
  primary-key sort stays last). SQL results are not sortable for anything but a
  plain `SELECT`, nor with `DISTINCT ON`, row locks (`FOR UPDATE`/`FOR SHARE`)
  or MySQL executable comments, and sorting is refused while a transaction is
  open.
* The SQL tab's danger dialog and read-only feedback rely on backend errors
  (`confirmationRequired`, `readOnlyViolation`); the UI never pre-scans SQL
  itself.
* `AppState.limits` is in-memory in the core; persisted UI limits live in
  `ui.json`.
* `profile_save` applies the secret change before persisting the profile; if
  the profile write then fails on a brand-new profile the secret is deleted
  best-effort, but an existing profile's changed password is not rolled back.
* MCP: the bridge requires the app to be running with MCP enabled (otherwise
  it answers the first request with `-32000` and exits 1, so the MCP client
  must be restarted/retried after enabling). Proposing by `connectionId`
  requires an open GUI session in Nullpunkt. The `--mcp` stdio bridge only
  serves local clients on the same machine; remote MCP clients are not
  supported by design.
* `query_export` uses a dedicated OS writer thread per export with a bounded
  channel; a hard process kill can still leave a partial file (normal errors
  and guard rejections remove it).
* Packaging: Rune's bundler produces Windows portable dir/zip and its
  self-extracting `win-setup` installer (plus MSIX where `makeappx` exists);
  msi/nsis targets are not provided. macOS/Linux bundles are built on their
  host OS with `--format` (formats are validated against the host target).

## Adding a string / adding a language

The startup language is decided by `i18n::init` in this order:

1. `NULLPUNKT_LANG=en|de` (debug builds only);
2. headless runs (`--scene`, `--snap`, `--tree`, `--list-scenes`) are English;
3. the choice saved in `ui.json` (Settings → Appearance → Language);
4. for the default choice "System", the system's first preferred language: any
   `de` variant gives German, everything else (or an undetectable language)
   gives English.

Choosing a language in Settings applies it at runtime
(`i18n::apply_language`) and retitles unnamed SQL tabs. **Every memo that shows
text must hash `I18N.locale()`** into its version, or it keeps the old language.
Messages that are already displayed (errors, notices) keep their language until
they are replaced. The macOS menu bar updates after a restart.

Catalogs are `crates/app/i18n/<layer>/{en,de}.json`, with layers `common`,
`errors`, `shell`, `manager`, `settings`, `backup`, `grid` and `sql`.
`crates/app/build.rs` compiles them in through `rune-i18n`.

* **Adding a string** — add the key to the matching layer in both `en.json` and
  `de.json`. Keys are `layer.section.item` in snake_case. Use `t!` for plain
  text, `tf!` for placeholders (`{{name}}`), `tn!` for plurals (`base.one` /
  `base.other`) and `tkey!` for keys. An unknown key fails the build, and
  `tests/i18n_catalog.rs` checks that both locales are complete.
* **Core errors** — `db-core` and `app-core` stay English. `i18n/errors.rs`
  matches their messages against the `errors` layer and translates them at
  display time. Database server messages, `pg_dump` output, logs and MCP
  replies stay English.
* **Adding a language** — add `<lang>.json` to every layer and register the
  locale in `crates/app/i18n/locales.json`, add a `Language` variant and its
  radio item in Settings → Appearance, then extend `select_locale` in
  `i18n.rs` and `QUERY_TITLE_PREFIXES` in `tabs.rs` (default tab titles of every
  language stay recognised). Number and date formats are catalog entries
  (`common.number.*`, `common.time.*`); error matching needs no code change.

## Running tests

```
cargo build --workspace --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Unit tests (SQL guard, lexer, ident, export, TLS plan, DTO serde, secrets,
ProfileStore, service logic, SQL helpers, grid helpers, explorer filtering,
backup argument builders, MCP protocol/tools, file sink, UI state machines)
always run. The keyring round-trip test touches the real OS credential store
and is ignored by default:

```
cargo test -p nullpunkt-db-core --features keyring -- --ignored keyring
```

`crates/db-core/tests/postgres_it.rs` reads `NULLPUNKT_TEST_PG_HOST`
(`localhost`), `NULLPUNKT_TEST_PG_PORT` (`5432`), `NULLPUNKT_TEST_PG_DB`
(`postgres`), `NULLPUNKT_TEST_PG_USER` (`postgres`), `NULLPUNKT_TEST_PG_PASSWORD`
(required; tests print `skipping: NULLPUNKT_TEST_PG_PASSWORD not set` and pass
when unset) and `NULLPUNKT_TEST_PG_SSLMODE` (`prefer`). Each test creates a
throw-away schema `np_test_<8 hex>` with fixtures and drops it with `CASCADE`
afterwards, even when an assertion panics.

`crates/db-core/tests/mysql_it.rs` reads `NULLPUNKT_TEST_MY_HOST` (`localhost`),
`NULLPUNKT_TEST_MY_PORT` (`3306`), `NULLPUNKT_TEST_MY_DB` (empty),
`NULLPUNKT_TEST_MY_USER` (`root`), `NULLPUNKT_TEST_MY_PASSWORD` (required;
tests print `skipping: NULLPUNKT_TEST_MY_PASSWORD not set` and pass when
unset) and `NULLPUNKT_TEST_MY_SSLMODE` (`prefer`). Each test creates its own
throw-away database `np_test_<8 hex>` and drops it afterwards, even when an
assertion panics.

### Headless UI tests and snapshots

`crates/app/tests/` drives the real app off-screen through
`App::headless_runtime` (clicks, keys, focus, timers, layout/accessibility
assertions) for the shell, sidebar, connection manager, grid, Structure, SQL,
settings, backup, MCP and panic recovery.

* `i18n_catalog.rs` checks catalog completeness (every key exists in `en` and
  `de`) and that no hardcoded UI strings remain.
* `i18n_de.rs` covers German UI rendering.

The binary exposes Rune's agent tooling in debug builds (`--list-scenes`,
`--scene`, `--snap`, `--tree`, `--script`, `--until-idle`, `--trace`) and every
demo scene is registered in `lib.rs` for deterministic screenshots (dark and
light variants of the sidebar, data grid, structure, SQL, danger, MCP,
settings and backup dialogs).

Light and dark visual checks:

```powershell
target\debug\nullpunkt.exe --list-scenes
target\debug\nullpunkt.exe --scene phase6b-sidebar-dark --snap sidebar-dark.png --settle
target\debug\nullpunkt.exe --scene phase6b-sidebar-light --snap sidebar-light.png --settle
target\debug\nullpunkt.exe --scene demo-data-dark --snap data-dark.png --settle
target\debug\nullpunkt.exe --scene demo-data-light --snap data-light.png --settle
```

Benchmarks (release; targets enforced by assertions):

```powershell
cargo test --release -p nullpunkt --test data_bench -- --ignored --nocapture
cargo test --release -p nullpunkt --test sql_bench -- --ignored --nocapture
```

Idle verification: run a scene cast with Rune's `--until-idle` / `--clip-out`
tooling (or inspect `animationFrameCount` / `idleAtFrame` in the clip sidecar)
to confirm frames stop once input settles, and use `NULLPUNKT_LAUNCH_TRACE` to
inspect cold-start marks.
