![Nullpunkt database client showing the public.orders table in dark mode](docs/nullpunkt.svg)

# Nullpunkt

A minimal, secure desktop database client written in Rust with a native
[Rune](https://github.com/anomalyco/rune) UI. PostgreSQL and MySQL/MariaDB are
supported engines and the app is a single native executable: no Node.js, no
browser engine and no WebView runtime.

## Why Nullpunkt?

The name combines the German words *Null* (zero) and *Punkt* (point).
It’s a nod to the “0.” at the start of a load time measured in fractions
of a second. The goal is to keep the client small and fast enough to open
a table and show its first rows in under a second.

## Features

* Multiple open sessions in the sidebar, each with its own schema selector,
  filterable table list and connection menu (disconnect, backup/restore for
  PostgreSQL, manage connections).
* Optional short tab label per connection (up to 12 characters), with an
  optional colour, shown on its tabs so open sessions are easy to tell apart.
  Tabs show no label unless one is set. Right-click a table name in the sidebar
  to copy its name or qualified name.
* Structure and Data tabs with a virtualized data grid (100,000+ rows), a cell
  inspector, server-side paging/filtering/sorting, and CSV/JSON export.
* A SQL tab with a syntax-highlighted editor, read-only guardrails and a danger
  confirmation dialog for destructive writes. Rename a query tab by
  double-clicking or right-clicking it, and save queries to reopen them later on
  any connection.
* Connection manager with OS-keyring password storage, SSL modes and SSH
  tunnels (password or private key in OpenSSH, PEM or PuTTY `.ppk` format;
  TOFU host keys) for PostgreSQL and MySQL/MariaDB.
* PostgreSQL backup and restore via `pg_dump`, `pg_restore` and `psql`
  (MySQL/MariaDB backup is not yet supported).
* An optional, loopback-only MCP server so MCP clients (Claude Code, Codex,
  Grok Build, OpenCode, Claude Desktop, …) can explore exposed connections, run
  read-only SQL and propose queries for review in the app.
* System/Dark/Light theming, a command palette, keyboard navigation and
  accessible controls.
* English and German; follows the system language (otherwise English) or the choice in Settings → Appearance.

Database logos are taken from [Simple Icons](https://simpleicons.org) (CC0-1.0).
The logos are trademarks of their respective owners and are shown only to
identify the database engine.

Some interface icons are based on [Lucide](https://lucide.dev) (ISC, with parts
from Feather under MIT). See [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

## Repository layout

| Path | Purpose |
|---|---|
| `crates/db-core` | UI-independent core library (`nullpunkt-db-core`, lib `db_core`): profiles, driver/session traits, DTOs, SQL guardrails, dialect-aware SQL helpers, export writers, secret-store trait/keyring, PostgreSQL and MySQL/MariaDB drivers and SSH tunnels |
| `crates/app-core` | UI-independent application logic (`nullpunkt-app-core`, lib `app_core`): core state, profile persistence, service functions, MCP endpoint/protocol/tools/`--mcp` bridge, backup/restore jobs |
| `crates/app` | Native desktop app (`nullpunkt`, lib `nullpunkt_app`, bin `nullpunkt`): Rune views, UI state, async bridge, theming, icons, packaging metadata |
| `docs/ARCHITECTURE.md` | Crate layout, traits, security model, async bridge, UI state/poll model, theming, performance design, MCP, backup/restore and SSH |

The dependency direction is `db-core` → `app-core` → `app`; the two core crates
never depend on Rune or a UI toolkit.

## Requirements

* Rust 1.94+ (edition 2024, workspace `resolver = "3"`, `rust-version = "1.94"`)
* Windows: MSVC build tools (`rc.exe` is used by `build.rs` to embed the exe
  icon and version info) — **no WebView2 or Node.js toolchain needed**
* macOS 13+ for a packaged app
* Linux: runtime libraries `libxkbcommon0` and `libwayland-client0` (plus
  `libxkbcommon-x11-0` / a Vulkan driver for X11 or software Vulkan)
* No OpenSSL, cmake or NASM needed: TLS uses `rustls` with the `ring` provider.

## Run the desktop app

```powershell
cargo run -p nullpunkt
```

Or use the Rune CLI for live development and packaging. Install it once:

```powershell
cargo install --git https://github.com/anomalyco/rune --rev 0e5f8f964e8aec95c4381af0bb019e2b6d19f865 rune-cli
```

```powershell
rune dev                                       # watch-and-restart dev loop (hot mode on macOS/Linux with dx)
rune bundle -p nullpunkt                       # release bundle -> target/bundle/
rune bundle -p nullpunkt --dry-run --json      # validate config and print the plan without building
```

The app identifier is `app.nullpunkt.client`, so existing config in
`%APPDATA%\app.nullpunkt.client` (Windows), `~/Library/Application Support/app.nullpunkt.client`
(macOS) or `~/.config/app.nullpunkt.client` (Linux) is used unchanged.

### Packaging (`rune bundle`)

Bundle settings live in `crates/app/rune.toml` (`[bundle]`):

* product name **Nullpunkt**, binary `nullpunkt`, identifier `app.nullpunkt.client`
* icon from `crates/app/assets/icon.png` (full icon set — `.ico`, `.icns` and
  PNG sizes — lives in `crates/app/assets/`; all of them are scaled from the
  2048 px master `app_icon.png` in the repository root)
* Windows default formats: `win-dir`, `win-zip`, `win-setup` (Rune's
  self-extracting `nullpunkt-windows-x86_64-setup.exe` installer; Rune does not
  ship msi/nsis builders). `msix` is available with `--format msix` where
  `makeappx` is installed.
* macOS/Linux: formats are validated against the host/target OS, so pass them
  explicitly where supported, e.g. `rune bundle -p nullpunkt --format app --format app-zip`
  or `--format dmg` on macOS, and `--format linux-dir --format tar-gz
  --format deb` (or `--format appimage`) on Linux.

The Windows executable icon and version resource are embedded by
`crates/app/build.rs` (`embed-resource` + `assets/nullpunkt.rc`) on top of
Rune's bundle metadata. The release script (`scripts/release.ps1`) bumps the
version in both places.

## Updates

Nullpunkt updates itself in place on Windows (via Rune's `rune-update` crate
and the out-of-process `--apply-update` supervisor). Installed copies check
about 10 seconds after startup and then once an hour, download and verify the
new payload in the background (Ed25519-signed `latest.json` manifest +
SHA-256 payload checksum), and show a compact blue **Update** button with a
download icon at the trailing end of the titlebar, just left of the caption
buttons. Clicking it restarts into the new version ("Restarting…" while the
handoff is in progress). After an update restart the previously open
connections and tabs are always restored, even if *Reopen last session on
startup* is off.

When the updater is disabled the button never appears:

* non-Windows targets, debug builds (`cargo run`, `target\debug\...`) and
  headless/scene/test runs;
* builds made without the `NULLPUNKT_UPDATE_PUBKEY` compile-time environment
  variable (or with an invalid/empty key) — these do no network I/O at all;
* portable/unmanaged runs, e.g. from `target\release` or an extracted
  `win-zip`/`win-dir` folder, MSIX/package-managed installs, and when the
  updates-disabled policy is set. Only installs made by the `win-setup`
  installer (`%LOCALAPPDATA%\Programs\Nullpunkt`, with `install.json` and an
  Apps & features entry) self-update.

The GitHub repository `PaulHarrer/nullpunkt` and its Releases **must be
public**: the updater reads the unauthenticated
`https://github.com/PaulHarrer/nullpunkt/releases/latest/download/latest.json`
feed and the release assets beside it.

### One-time signing key setup

The Ed25519 public key is compiled into the app as the trust root; the matching
secret seed signs each release manifest and must never be committed to the
repository.

```powershell
# 1. Generate a keypair (seed 0600 on Unix; keep it outside the repo).
rune-update-sign keygen --out "$env:USERPROFILE\.nullpunkt\update-signing-seed.txt"
#    Output prints public_key_base64 (and secret_key_base64 when --out is omitted).

# 2. Store the seed as a user environment variable (or a CI secret) and the
#    public key as the build-time variable.
$seed = (Get-Content -Raw "$env:USERPROFILE\.nullpunkt\update-signing-seed.txt").Trim()
setx NULLPUNKT_UPDATE_SEED $seed
setx NULLPUNKT_UPDATE_PUBKEY "<public_key_base64 from keygen>"

# 3. Install the signing tool (and `rune` from the same pinned revision):
cargo install --git https://github.com/anomalyco/rune --rev 0e5f8f964e8aec95c4381af0bb019e2b6d19f865 rune-update --features manifest-sign
cargo install --git https://github.com/anomalyco/rune --rev 0e5f8f964e8aec95c4381af0bb019e2b6d19f865 rune-cli
```

Release builds (`cargo build --release` or `rune bundle`) must be made with
`NULLPUNKT_UPDATE_PUBKEY` set in the environment; without it the released app
simply has the updater disabled.

### Releasing

```powershell
# Preview every step (no file changes, commits, pushes or uploads):
pwsh ./scripts/release.ps1 -Version 0.1.0 -DryRun

# Real release (requires clean git tree, NULLPUNKT_UPDATE_PUBKEY,
# NULLPUNKT_UPDATE_SEED, rune, rune-update-sign and gh):
pwsh ./scripts/release.ps1 -Version 0.1.0
```

The first release can use the current version; the bump commit is skipped when
the version is already current.

The script verifies the clean tree, bumps `[workspace.package] version` in
`Cargo.toml` and the version resource in `crates/app/assets/nullpunkt.rc`, runs
`rune bundle -p nullpunkt` (`win-dir`, `win-zip`, `win-setup`), signs `latest.json` from
`target/bundle/nullpunkt.bundle.json` with a monotonic sequence derived from the
version (`major*1000000 + minor*1000 + patch`, e.g. `0.1.0` → `1000`,
`0.2.0` → `2000`), commits and tags `v<version>`, pushes, and runs
`gh release create v<version>`
uploading `latest.json`, `nullpunkt-windows-x86_64.zip` (in-app update payload,
manifest target `windows-x86_64`) and `nullpunkt-windows-x86_64-setup.exe`
(installer / manual fallback, target `windows-x64-setup`). For a manual/manual
pipeline, the equivalent signing command is:

```powershell
rune-update-sign manifest --app nullpunkt --artifact nullpunkt --channel stable `
  --version 0.1.0 --sequence 1000 `
  --from-bundle target\bundle\nullpunkt.bundle.json@https://github.com/PaulHarrer/nullpunkt/releases/download/v0.1.0 `
  --key-env NULLPUNKT_UPDATE_SEED -o target\bundle\latest.json
```

The release script remaps local build paths (`--remap-path-prefix`), so the
executable does not contain the builder's user folder or checkout path. It scans
the built files and stops before committing, tagging or uploading if such a path
is still present. Plain `cargo build --release` and a direct `rune bundle` do not
remap paths, so do not publish their output.

### Third-party license notices

The Rust crate licenses shipped in the Windows bundle live in
`THIRD-PARTY-LICENSES.md` (generated by `cargo-about`; `about.toml` and
`about.hbs` are the configuration and template). Rerun after dependency changes:

```powershell
cargo install cargo-about --locked --features cli
cargo about generate --manifest-path crates/app/Cargo.toml `
  --target x86_64-pc-windows-msvc --locked `
  --output-file THIRD-PARTY-LICENSES.md about.hbs
```

## MySQL / MariaDB

Nullpunkt targets **MySQL 8+** and **MariaDB 10.5+**. In MySQL/MariaDB,
"schemas" are databases: the sidebar lists databases as schemas, the Connection
Manager's **Database** field is optional (leave it empty to connect without a
default database and browse all databases), and the default user is `root`.
MySQL system schemas are `information_schema`, `mysql`, `performance_schema`
and `sys`. Backup and restore is **not yet supported** for MySQL/MariaDB
connections; the backup/restore actions are hidden and rejected.

## Build & test (Rust)

```powershell
cargo build --workspace
cargo build --workspace --release
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

### Headless snapshots and demos

The app embeds deterministic demo scenes (no database or keyring needed):

```powershell
# list registered scenes
target\debug\nullpunkt.exe --list-scenes

# render a scene to PNG (headless, no window)
target\debug\nullpunkt.exe --scene phase6b-sidebar-dark --snap out.png --settle
target\debug\nullpunkt.exe --scene demo-data-light --snap data.png --settle --size 1280x820

# inspect layout / accessibility tree
target\debug\nullpunkt.exe --scene demo --tree tree.json
```

Set `NULLPUNKT_LAUNCH_TRACE=1` (stderr) or `NULLPUNKT_LAUNCH_TRACE=<path>` to
write Rune's launch marks (microseconds since process start), metrics and notes
shortly after the first frame — useful for cold-start measurements.

### Keyring round-trip test

The OS keyring store is behind the `keyring` feature of `nullpunkt-db-core`.
Its round-trip test is ignored by default because it touches the real OS
credential store (it uses a random profile UUID and deletes its entry again):

```powershell
cargo test -p nullpunkt-db-core --features keyring -- --ignored keyring
```

### PostgreSQL integration tests

PostgreSQL integration tests in `crates/db-core/tests/postgres_it.rs` are
skipped (and pass) unless a password is provided:

```powershell
$env:NULLPUNKT_TEST_PG_PASSWORD = "<password>"
# optional: NULLPUNKT_TEST_PG_HOST (localhost), _PORT (5432), _DB (postgres),
#           _USER (postgres), _SSLMODE (prefer)
cargo test -p nullpunkt-db-core --test postgres_it
```

### MySQL/MariaDB integration tests

MySQL integration tests in `crates/db-core/tests/mysql_it.rs` are skipped (and
pass) unless a password is provided:

```powershell
$env:NULLPUNKT_TEST_MY_PASSWORD = "<password>"
# optional: NULLPUNKT_TEST_MY_HOST (localhost), _PORT (3306), _DB (empty),
#           _USER (root), _SSLMODE (prefer)
cargo test -p nullpunkt-db-core --test mysql_it
```

### Test data

For manual testing, `scripts/seed-test-db.ps1` creates test tables
(`customers`, `products`, `orders`, `order_items`, `all_types`), the
`order_summary` view and the `order_status` enum in the schema
`nullpunkt_test`. Rerunning it truncates the tables first, so rows are not
duplicated; `-Drop` drops and recreates the schema instead. In debug builds,
Settings › Debug can seed a saved connection without `psql`.

```powershell
# localhost:5432, database postgres, user postgres; prompts for the password
# (or uses $env:PGPASSWORD when it is set)
pwsh ./scripts/seed-test-db.ps1

# bigger data set, drop and recreate the schema first
./scripts/seed-test-db.ps1 -Database mydb -Rows 100000 -Drop
```

If PowerShell blocks local scripts, allow them for the current session with
`Set-ExecutionPolicy -Scope Process Bypass`. `Get-Help ./scripts/seed-test-db.ps1 -Full`
lists all parameters (`-DbHost`, `-Port`, `-Database`, `-User`, `-Password`,
`-Schema`, `-Rows`, `-Drop`, `-PsqlPath`).

### Benchmarks

```powershell
cargo test --release -p nullpunkt --test data_bench -- --ignored --nocapture
cargo test --release -p nullpunkt --test sql_bench -- --ignored --nocapture
```

### Optional checks

```powershell
# compile the database core without any driver (registry has no drivers)
cargo build -p nullpunkt-db-core --no-default-features
```

## Connect an MCP client

Nullpunkt can act as an MCP server for Claude Code, Codex, Grok Build,
OpenCode or Claude Desktop: MCP clients can explore connections you expose,
run **read-only** SQL on them, read your SQL editor tabs, and hand you SQL
proposals to review and run yourself. MCP is disabled by default; the endpoint
is loopback-only and protected by a random token.

1. Open **Settings → MCP** (gear in the status bar) and enable MCP (confirm).
   Nullpunkt listens on `127.0.0.1:<random port>` while the app is running.
2. Expose the connections MCP clients may see with the per-profile switches in
   Settings → MCP. Exposed profiles get an MCP badge in the connection list;
   everything else is invisible to MCP.
3. Pick your client in Settings → MCP and copy the ready-made snippet (it
   contains the absolute path of the running executable). Replace
   `<path-to-nullpunkt>` below with that path:

   **Claude Code** — run in a terminal (add `--scope user` to make it
   available in all projects):

   ```sh
   claude mcp add nullpunkt -- "<path-to-nullpunkt>" --mcp
   ```

   **Codex** — run in a terminal, or add the TOML block to
   `~/.codex/config.toml`:

   ```sh
   codex mcp add nullpunkt -- "<path-to-nullpunkt>" --mcp
   ```

   ```toml
   [mcp_servers.nullpunkt]
   command = '<path-to-nullpunkt>'
   args = ["--mcp"]
   ```

   **Grok Build** — run in a terminal (add `--scope project` to store it in
   the repo config):

   ```sh
   grok mcp add nullpunkt -- "<path-to-nullpunkt>" --mcp
   ```

   **OpenCode** — add to `opencode.json` (project) or
   `~/.config/opencode/opencode.json` (global):

   ```json
   {
     "$schema": "https://opencode.ai/config.json",
     "mcp": {
       "nullpunkt": {
         "type": "local",
         "command": ["<path-to-nullpunkt>", "--mcp"],
         "enabled": true
       }
     }
   }
   ```

   **Claude Desktop** — merge the JSON entry into `claude_desktop_config.json`:
   * Windows: `%APPDATA%\Claude\claude_desktop_config.json`
   * macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`

   ```json
   {
     "mcpServers": {
       "nullpunkt": {
         "command": "<path-to-nullpunkt>",
         "args": ["--mcp"]
       }
     }
   }
   ```

   From a development build the bridge binary is `target\release\nullpunkt.exe`
   (`--mcp` is handled before Rune or logging initializes, so stdout stays a
   clean MCP channel).

4. Restart the client (or reload its MCP servers) so it launches
   `nullpunkt --mcp`. Keep Nullpunkt running with MCP enabled while the client
   is using it.

**What MCP clients can do**

* List exposed connections, schemas, tables and table structure (columns,
  primary keys, indexes, foreign keys).
* Run read-only SQL (`SELECT`, `VALUES`, `TABLE`, `SHOW`, `EXPLAIN` without
  `ANALYZE`, read-only `WITH`) on a dedicated forced-read-only session:
  default 100 rows per statement (max 1000), cells cut at 2000 characters,
  512 KiB output cap, statement timeout capped at 60 s. Writes, DDL,
  transaction/session control and other statements are rejected.
* Read SQL editor tabs that belong to exposed connections.
* Propose any SQL — including `INSERT`/`UPDATE`/`DELETE`/DDL — into a
  "MCP" panel on a SQL tab. Proposals are **never executed by MCP**:
  you insert the SQL into the editor and run it yourself through the normal
  guards (read-only check and the danger confirmation dialog).

**What MCP clients cannot do**

* Execute writes or DDL through MCP, or run anything that is not read-only.
* See connections you have not exposed, or any password, host or username
  (credentials stay in the OS keyring and the backend).
* Do anything while Nullpunkt is not running or MCP is disabled.
* Connect from other machines: the listener binds `127.0.0.1` only and
  requires the random token stored in the user-only endpoint file.

### MCP troubleshooting

* **"Nullpunkt is not running or MCP is disabled" / JSON-RPC error `-32000`**
  — start Nullpunkt and enable Settings → MCP, then restart the MCP client
  (or its `nullpunkt` MCP server) so the bridge reconnects.
* **MCP is disabled again after editing settings** — MCP settings are in
  `mcp.json` (`enabled`, `exposedProfileIds`) in the app config directory
  (`%APPDATA%\app.nullpunkt.client` on Windows,
  `~/Library/Application Support/app.nullpunkt.client` on macOS,
  `~/.config/app.nullpunkt.client` on Linux). A corrupt file or unknown
  `version` is backed up to `mcp.json.corrupt-<millis>` and MCP starts
  disabled.
* **A client lost its connection / you want to revoke clients** — click
  **Disconnect clients** in Settings → MCP. This rotates the token, rewrites
  the endpoint file and drops all connected clients; restart the client
  so the bridge uses the new token. The port and token also change every
  time Nullpunkt starts or MCP is re-enabled, so restart the client after
  restarting Nullpunkt.
* **"No open Nullpunkt session for this connection"** — a proposal targeting
  a `connectionId` needs an open connection to that profile in Nullpunkt;
  connect to it in Nullpunkt first (or ask the MCP client to target an
  existing SQL tab).

## Troubleshooting

* **Startup/render failure** — startup errors (for example an unwritable
  config directory) show the fatal error panel instead of a blank window. A
  panic in a view, poll, handler or update shows the same panel with a
  **Reload interface** action; the panic is logged through `tracing` and
  appended to `crash.log` in the config directory
  (`%APPDATA%\app.nullpunkt.client\crash.log` on Windows), including a process
  panic hook for unrecoverable panics.
* **First frame / rendering** — on Windows the window opens on Rune's CPU
  painter (`CpuFirst::Auto`) and hands over to the GPU in the background;
  custom effect shaders are prewarmed after the first present. If rendering
  looks wrong, check the terminal/log output and `RUNE_GPU_LOG=1`.
* **Linux libraries** — a missing `libxkbcommon.so.0` or
  `libwayland-client.so.0` prevents the window from opening; install the
  runtime packages listed under Requirements.
* **Slow startup diagnosis** — set `NULLPUNKT_LAUNCH_TRACE=<file>` and inspect
  the `launch-mark` lines to see where launch time went.

### Keyboard shortcuts

`Mod` is `Ctrl` on Windows/Linux and `Cmd` on macOS.

| Shortcut | Action |
|---|---|
| `Mod+K` | Toggle command palette (works while typing) |
| `Mod+T` | New SQL tab (active session) |
| `Mod+W` | Close active tab |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab |
| `Mod+Shift+C` | Open Connection Manager |
| `/` | Focus table filter (sidebar) |
| `F5` | Refresh scoped tables; in the Data tab refresh the current page |
| `↑` / `↓`, `Enter`, `Shift+Enter` | Navigate list; open Data / Structure tab |
| `Esc` | Close palette / top-most dialog / inspector; cancel a running query |
| `Mod+Enter` | Run SQL in the editor (selection if non-empty, else whole editor) |
| `Mod+S` | Save the query of the active SQL tab |
| `↑↓←→`, `PageUp/PageDown`, `Home/End`, `Ctrl+Home/End` | Grid cell navigation |
| `Enter` / double-click | Open the cell inspector (grid) |
| `Mod+C` | Copy the selected cell's full text (grid) |
| `Shift+End`, `Ctrl+A`, … | Standard editor selection/editing keys; the selection is what runs |

## Feature flags (`nullpunkt-db-core`)

| Feature | Default | Meaning |
|---|---|---|
| `postgres` | yes | PostgreSQL driver (`tokio-postgres` + `rustls`/`ring`) |
| `mysql` | no | MySQL/MariaDB driver (`mysql_async` + `rustls`/`ring`); requires `ssh` |
| `ssh` | yes via `postgres`/`mysql` | SSH tunnels (`russh`/`ring`) |
| `keyring` | no | `KeyringStore`: OS keyring via `keyring` v3 (native backends only, no OpenSSL) |
| `sqlite`, `mssql` | no | reserved placeholders, no drivers yet |

The `nullpunkt` app crate enables `postgres`, `mysql` and `keyring`; the
`nullpunkt-app-core` crate enables `mysql` (PostgreSQL is the default feature
of `nullpunkt-db-core`).

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the crate layout, async
bridge, UI state/poll model, theming, performance design, security model and
the MCP integration (transport, authentication, threat model, read-only
enforcement, proposals, tools and limits).

## License

Licensed under the [GNU General Public License v3.0](LICENSE). Third-party
material is listed in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md), and the
licenses of the Rust crates linked into the Windows binary are listed in
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).
