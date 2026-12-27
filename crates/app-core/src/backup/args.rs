//! Pure argument/environment builders and helpers for the external PostgreSQL
//! tools (`pg_dump`, `pg_restore`, `psql`).
//!
//! Security notes:
//! * Passwords are never accepted here and never become command-line
//!   arguments. They are handed to the child process only through the
//!   `PGPASSWORD` environment variable in the runner.
//! * Backup/restore is refused for profiles with an enabled SSH tunnel and
//!   restore is refused for read-only profiles.

use std::ffi::OsString;
use std::path::Path;

use db_core::{ConnectionProfile, DbError, DbKind, SslMode};

use crate::dto::{BackupContent, BackupFormat, BackupOptions, RestoreOptions};

/// Validate that a profile can be used for a backup.
pub fn validate_backup_profile(profile: &ConnectionProfile) -> Result<(), DbError> {
    profile.validate()?;
    if profile.kind != DbKind::Postgres {
        return Err(DbError::Unsupported(format!(
            "backup/restore is only implemented for PostgreSQL (got {})",
            profile.kind.label()
        )));
    }
    if profile
        .ssh_tunnel
        .as_ref()
        .is_some_and(|tunnel| tunnel.enabled)
    {
        return Err(DbError::Unsupported(
            "Backup and restore are not yet supported for connections that use an SSH tunnel."
                .into(),
        ));
    }
    Ok(())
}

/// Validate that a profile can be used for a restore: backups are read-only
/// operations, restores write to the database and therefore require an
/// explicit read-write profile.
pub fn validate_restore_profile(profile: &ConnectionProfile) -> Result<(), DbError> {
    validate_backup_profile(profile)?;
    if profile.read_only {
        return Err(DbError::Config(
            "cannot restore into a read-only connection; turn off read-only for this profile in the Connection Manager".into(),
        ));
    }
    Ok(())
}

fn push_connection_args(args: &mut Vec<OsString>, profile: &ConnectionProfile) {
    args.push("--host".into());
    args.push(profile.host.clone().into());
    args.push("--port".into());
    args.push(profile.port.to_string().into());
    args.push("--username".into());
    args.push(profile.username.clone().into());
    args.push("--dbname".into());
    args.push(profile.database.clone().into());
}

/// Build the argument vector for `pg_dump`.
pub fn build_backup_args(
    profile: &ConnectionProfile,
    output: &Path,
    options: &BackupOptions,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    push_connection_args(&mut args, profile);
    args.push("--file".into());
    args.push(output.as_os_str().to_os_string());
    args.push(match options.format {
        BackupFormat::Custom => "--format=c".into(),
        BackupFormat::Plain => "--format=p".into(),
        // Restore-only formats; `create_backup` rejects them before building
        // args, but keep the mapping exhaustive and sensible.
        BackupFormat::Tar => "--format=t".into(),
        BackupFormat::Directory => "--format=d".into(),
    });
    args.push("--verbose".into());
    for schema in &options.schemas {
        args.push(format!("--schema={schema}").into());
    }
    match options.content {
        BackupContent::All => {}
        BackupContent::SchemaOnly => args.push("--schema-only".into()),
        BackupContent::DataOnly => args.push("--data-only".into()),
    }
    if options.no_owner {
        args.push("--no-owner".into());
    }
    if options.no_privileges {
        args.push("--no-privileges".into());
    }
    if let Some(level) = options.compression {
        args.push(format!("--compress={level}").into());
    }
    args
}

/// True when a backup will be written as a gzip-compressed file: plain SQL
/// format with a positive gzip compression level.
pub fn backup_is_gzip_output(options: &BackupOptions) -> bool {
    options.format == BackupFormat::Plain && options.compression.unwrap_or(0) > 0
}

/// Where a restore reads its input from: a filesystem path (file or directory
/// for directory format) or the tool's stdin (gzip-compressed sources are
/// decompressed and streamed into stdin).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreInput<'a> {
    Path(&'a Path),
    Stdin,
}

/// Build the argument vector for `pg_restore` (custom, tar and directory
/// formats) or `psql` (plain SQL format).
///
/// For plain SQL (`psql`), `clean` and `no_owner` do not apply and are
/// ignored; `exitOnError` maps to `-v ON_ERROR_STOP=1`, `singleTransaction`
/// to `--single-transaction`, and `--no-psqlrc` is always passed. With
/// [`RestoreInput::Stdin`] no `--file` argument is added so `psql` reads the
/// script from stdin.
///
/// Directory format with [`RestoreInput::Stdin`] is not supported (a directory
/// cannot be streamed); callers never construct it.
pub fn build_restore_args(
    profile: &ConnectionProfile,
    input: RestoreInput<'_>,
    format: BackupFormat,
    options: &RestoreOptions,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    push_connection_args(&mut args, profile);
    match format {
        BackupFormat::Custom | BackupFormat::Tar | BackupFormat::Directory => {
            debug_assert!(
                !(matches!(format, BackupFormat::Directory)
                    && matches!(input, RestoreInput::Stdin)),
                "directory-format restore cannot read from stdin"
            );
            let format_flag = match format {
                BackupFormat::Custom => "--format=c",
                BackupFormat::Tar => "--format=t",
                BackupFormat::Directory => "--format=d",
                BackupFormat::Plain => "--format=p",
            };
            args.push("--verbose".into());
            args.push(format_flag.into());
            if options.clean {
                args.push("--clean".into());
                args.push("--if-exists".into());
            }
            if options.no_owner {
                args.push("--no-owner".into());
            }
            if options.single_transaction {
                args.push("--single-transaction".into());
            }
            if options.exit_on_error {
                args.push("--exit-on-error".into());
            }
            if let RestoreInput::Path(path) = input {
                args.push(path.as_os_str().to_os_string());
            }
        }
        BackupFormat::Plain => {
            if let RestoreInput::Path(path) = input {
                args.push("--file".into());
                args.push(path.as_os_str().to_os_string());
            }
            if options.exit_on_error {
                args.push("-v".into());
                args.push("ON_ERROR_STOP=1".into());
            }
            if options.single_transaction {
                args.push("--single-transaction".into());
            }
            args.push("--no-psqlrc".into());
        }
    }
    args
}

/// libpq `PGSSLMODE` value for a profile SSL mode.
pub fn ssl_mode_libpq(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify-ca",
        SslMode::VerifyFull => "verify-full",
    }
}

/// Environment variables describing the connection for a libpq tool.
///
/// `PGPASSWORD` is deliberately *not* included here: the secret is attached
/// directly to the child command in the runner and never stored in this
/// list (which is safe to inspect in tests).
pub fn build_tool_env(profile: &ConnectionProfile) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    env.push(("PGAPPNAME".into(), "nullpunkt".into()));
    env.push((
        "PGSSLMODE".into(),
        ssl_mode_libpq(profile.ssl.mode).to_string(),
    ));
    if profile.connect_timeout_ms > 0 {
        // libpq's PGCONNECT_TIMEOUT is in whole seconds.
        let seconds = profile.connect_timeout_ms.div_ceil(1000).max(1);
        env.push(("PGCONNECT_TIMEOUT".into(), seconds.to_string()));
    }
    if let Some(root_cert) = &profile.ssl.root_cert_path {
        env.push((
            "PGSSLROOTCERT".into(),
            root_cert.to_string_lossy().into_owned(),
        ));
    }
    env
}

/// Classify a restore source from its first bytes (raw or gzip-decompressed):
///
/// * `PGDMP` magic → [`BackupFormat::Custom`].
/// * tar header (`ustar` at offset 257) whose first entry name is exactly
///   `toc.dat` → [`BackupFormat::Tar`]; any other tar archive is rejected.
/// * anything else → [`BackupFormat::Plain`].
pub fn classify_backup_prefix(prefix: &[u8]) -> Result<BackupFormat, DbError> {
    if prefix.starts_with(b"PGDMP") {
        return Ok(BackupFormat::Custom);
    }
    if is_tar_header(prefix) {
        let name_field = &prefix[..100.min(prefix.len())];
        let end = name_field
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(name_field.len());
        if &name_field[..end] == b"toc.dat" {
            return Ok(BackupFormat::Tar);
        }
        return Err(DbError::InvalidInput(
            "this tar archive is not a pg_dump tar-format backup; extract it and choose the folder (directory format) or the contained file".into(),
        ));
    }
    Ok(BackupFormat::Plain)
}

fn is_tar_header(prefix: &[u8]) -> bool {
    prefix.len() >= 262 && &prefix[257..262] == b"ustar"
}

/// Format a Unix timestamp as `YYYYMMDD_HHMM` (UTC).
pub fn format_timestamp_utc(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}")
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year0 = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year0 + 1 } else { year0 };
    (year, month as u32, day as u32)
}

/// Default backup file name: `<database>_<YYYYMMDD_HHMM>.dump` / `.sql` /
/// `.sql.gz`. `compressed` only affects plain SQL (gzip-compressed output);
/// it is ignored for every other format.
pub fn default_backup_file_name(
    database: &str,
    format: BackupFormat,
    compressed: bool,
    unix_secs: u64,
) -> String {
    let mut base = String::new();
    for ch in database.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            base.push(ch);
        } else {
            base.push('_');
        }
    }
    if base.is_empty() {
        base.push_str("database");
    }
    let extension = match format {
        BackupFormat::Custom => "dump",
        BackupFormat::Plain if compressed => "sql.gz",
        BackupFormat::Plain => "sql",
        // Restore-only formats; sensible extensions for completeness.
        BackupFormat::Tar => "tar",
        BackupFormat::Directory => "dir",
    };
    format!("{base}_{}.{extension}", format_timestamp_utc(unix_secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::{SshTunnelConfig, SslConfig};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn profile(read_only: bool) -> ConnectionProfile {
        ConnectionProfile {
            id: Uuid::new_v4(),
            name: "local".into(),
            kind: DbKind::Postgres,
            host: "db.example".into(),
            port: 5435,
            database: "app".into(),
            username: "appuser".into(),
            ssl: SslConfig::default(),
            read_only,
            statement_timeout_ms: 30_000,
            connect_timeout_ms: 10_000,
            tab_label: None,
            tab_color: None,
            ssh_tunnel: None,
        }
    }

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn backup_options(format: BackupFormat) -> BackupOptions {
        BackupOptions {
            format,
            schemas: Vec::new(),
            content: BackupContent::All,
            no_owner: false,
            no_privileges: false,
            compression: None,
        }
    }

    fn restore_options() -> RestoreOptions {
        RestoreOptions {
            clean: false,
            no_owner: false,
            single_transaction: false,
            exit_on_error: false,
        }
    }

    #[test]
    fn backup_args_include_schema_format_and_content_flags() {
        let profile = profile(true);
        let mut options = backup_options(BackupFormat::Custom);
        options.schemas = vec!["public".into(), "sales".into()];
        options.content = BackupContent::SchemaOnly;
        options.no_owner = true;
        options.no_privileges = true;

        let args = strings(&build_backup_args(
            &profile,
            Path::new("/tmp/out.dump"),
            &options,
        ));
        let joined = args.join(" ");
        assert_eq!(
            args[..10],
            [
                "--host",
                "db.example",
                "--port",
                "5435",
                "--username",
                "appuser",
                "--dbname",
                "app",
                "--file",
                "/tmp/out.dump",
            ]
        );
        assert!(joined.contains("--format=c"));
        assert!(joined.contains("--verbose"));
        assert!(joined.contains("--schema=public"));
        assert!(joined.contains("--schema=sales"));
        assert!(joined.contains("--schema-only"));
        assert!(!joined.contains("--data-only"));
        assert!(joined.contains("--no-owner"));
        assert!(joined.contains("--no-privileges"));

        // Plain format with data-only and no schemas.
        let mut plain = backup_options(BackupFormat::Plain);
        plain.content = BackupContent::DataOnly;
        let args = strings(&build_backup_args(&profile, Path::new("out.sql"), &plain));
        let joined = args.join(" ");
        assert!(joined.contains("--format=p"));
        assert!(joined.contains("--data-only"));
        assert!(!joined.contains("--schema-only"));
        assert!(!joined.contains("--schema="));
        assert!(!joined.contains("--no-owner"));
        assert!(!joined.contains("--no-privileges"));

        // All content adds no content flag.
        let args = strings(&build_backup_args(
            &profile,
            Path::new("out.dump"),
            &backup_options(BackupFormat::Custom),
        ));
        let joined = args.join(" ");
        assert!(!joined.contains("--schema-only"));
        assert!(!joined.contains("--data-only"));
    }

    #[test]
    fn backup_args_pass_compression_level_when_configured() {
        let profile = profile(false);

        let mut custom = backup_options(BackupFormat::Custom);
        custom.compression = Some(9);
        let args = strings(&build_backup_args(&profile, Path::new("out.dump"), &custom));
        assert!(args.iter().any(|arg| arg == "--compress=9"));
        assert!(!backup_is_gzip_output(&custom));

        let mut plain = backup_options(BackupFormat::Plain);
        plain.compression = Some(6);
        let args = strings(&build_backup_args(
            &profile,
            Path::new("out.sql.gz"),
            &plain,
        ));
        assert!(args.iter().any(|arg| arg == "--compress=6"));
        assert!(backup_is_gzip_output(&plain));

        let args = strings(&build_backup_args(
            &profile,
            Path::new("out.dump"),
            &backup_options(BackupFormat::Custom),
        ));
        assert!(args.iter().all(|arg| !arg.starts_with("--compress")));

        let mut plain = backup_options(BackupFormat::Plain);
        plain.compression = Some(0);
        assert!(!backup_is_gzip_output(&plain));
        let args = strings(&build_backup_args(&profile, Path::new("out.sql"), &plain));
        assert!(args.iter().any(|arg| arg == "--compress=0"));
    }

    #[test]
    fn restore_args_for_custom_format_follow_options() {
        let profile = profile(false);
        let mut options = restore_options();
        options.clean = true;
        options.no_owner = true;
        options.single_transaction = true;
        options.exit_on_error = true;

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("b.dump")),
            BackupFormat::Custom,
            &options,
        ));
        let joined = args.join(" ");
        assert!(joined.contains("--verbose"));
        assert!(joined.contains("--format=c"));
        assert!(joined.contains("--clean"));
        assert!(joined.contains("--if-exists"));
        assert!(joined.contains("--no-owner"));
        assert!(joined.contains("--single-transaction"));
        assert!(joined.contains("--exit-on-error"));
        assert_eq!(args.last().map(String::as_str), Some("b.dump"));
        assert_eq!(args[0], "--host");

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("b.dump")),
            BackupFormat::Custom,
            &restore_options(),
        ));
        let joined = args.join(" ");
        for flag in [
            "--clean",
            "--if-exists",
            "--no-owner",
            "--single-transaction",
            "--exit-on-error",
        ] {
            assert!(!joined.contains(flag), "unexpected {flag}");
        }
    }

    #[test]
    fn restore_args_for_plain_format_use_psql_flags() {
        let profile = profile(false);
        let mut options = restore_options();
        options.clean = true;
        options.no_owner = true;
        options.single_transaction = true;
        options.exit_on_error = true;

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("dump.sql")),
            BackupFormat::Plain,
            &options,
        ));
        let joined = args.join(" ");
        assert!(joined.contains("--file dump.sql"));
        assert!(joined.contains("-v ON_ERROR_STOP=1"));
        assert!(joined.contains("--single-transaction"));
        assert!(joined.contains("--no-psqlrc"));
        // Not applicable to plain SQL and ignored.
        for flag in ["--clean", "--if-exists", "--no-owner", "--exit-on-error"] {
            assert!(!joined.contains(flag), "unexpected {flag}");
        }

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("dump.sql")),
            BackupFormat::Plain,
            &restore_options(),
        ));
        let joined = args.join(" ");
        assert!(!joined.contains("ON_ERROR_STOP"));
        assert!(!joined.contains("--single-transaction"));
        assert!(joined.contains("--no-psqlrc"));
    }

    #[test]
    fn restore_args_for_tar_and_directory_formats_use_pg_restore() {
        let profile = profile(false);
        let mut options = restore_options();
        options.clean = true;
        options.no_owner = true;
        options.single_transaction = true;
        options.exit_on_error = true;

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("b.tar")),
            BackupFormat::Tar,
            &options,
        ));
        let joined = args.join(" ");
        assert!(joined.contains("--verbose"));
        assert!(joined.contains("--format=t"));
        assert!(joined.contains("--clean --if-exists"));
        assert!(joined.contains("--no-owner"));
        assert!(joined.contains("--single-transaction"));
        assert!(joined.contains("--exit-on-error"));
        assert_eq!(args.last().map(String::as_str), Some("b.tar"));
        assert_eq!(args[0], "--host");

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("dumpdir")),
            BackupFormat::Directory,
            &restore_options(),
        ));
        let joined = args.join(" ");
        assert!(joined.contains("--verbose"));
        assert!(joined.contains("--format=d"));
        assert!(!joined.contains("--clean"));
        assert!(!joined.contains("--if-exists"));
        assert_eq!(args.last().map(String::as_str), Some("dumpdir"));
    }

    #[test]
    fn restore_args_for_stdin_omit_input_paths() {
        let profile = profile(false);
        let mut options = restore_options();
        options.clean = true;
        options.exit_on_error = true;

        for (format, format_flag) in [
            (BackupFormat::Custom, "--format=c"),
            (BackupFormat::Tar, "--format=t"),
        ] {
            let args = strings(&build_restore_args(
                &profile,
                RestoreInput::Stdin,
                format,
                &options,
            ));
            let joined = args.join(" ");
            assert!(joined.contains(format_flag));
            assert!(joined.contains("--verbose"));
            assert!(joined.contains("--clean --if-exists"));
            assert!(joined.contains("--exit-on-error"));
            assert!(
                args.iter()
                    .all(|arg| !arg.ends_with(".dump") && !arg.ends_with(".tar")),
                "unexpected input path in {joined}"
            );
        }

        let args = strings(&build_restore_args(
            &profile,
            RestoreInput::Stdin,
            BackupFormat::Plain,
            &options,
        ));
        let joined = args.join(" ");
        assert!(!joined.contains("--file"));
        assert!(joined.contains("-v ON_ERROR_STOP=1"));
        assert!(joined.contains("--no-psqlrc"));
    }

    #[test]
    fn password_is_never_in_args_or_tool_env() {
        let profile = profile(false);
        let mut options = backup_options(BackupFormat::Custom);
        options.schemas = vec!["public".into()];
        let args = strings(&build_backup_args(
            &profile,
            Path::new("out.dump"),
            &options,
        ));
        let restore_args = strings(&build_restore_args(
            &profile,
            RestoreInput::Path(Path::new("in.dump")),
            BackupFormat::Custom,
            &restore_options(),
        ));
        for list in [&args, &restore_args] {
            for arg in list {
                assert!(!arg.to_ascii_lowercase().contains("password"));
                assert_ne!(arg, "PGPASSWORD");
            }
        }
        let env = build_tool_env(&profile);
        assert!(env.iter().all(|(key, _)| key != "PGPASSWORD"));
        assert!(env.iter().all(|(_, value)| !value.contains("secret")));
    }

    #[test]
    fn tool_env_maps_ssl_timeout_and_app_name() {
        let mut profile = profile(false);
        profile.connect_timeout_ms = 10_000;
        let env = build_tool_env(&profile);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("PGAPPNAME"), Some("nullpunkt"));
        assert_eq!(get("PGSSLMODE"), Some("prefer"));
        assert_eq!(get("PGCONNECT_TIMEOUT"), Some("10"));
        assert_eq!(get("PGSSLROOTCERT"), None);

        profile.ssl.mode = SslMode::Disable;
        profile.connect_timeout_ms = 10_500;
        profile.ssl.root_cert_path = Some(PathBuf::from("/etc/ssl/root.pem"));
        let env = build_tool_env(&profile);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("PGSSLMODE"), Some("disable"));
        assert_eq!(get("PGCONNECT_TIMEOUT"), Some("11"));
        assert_eq!(get("PGSSLROOTCERT"), Some("/etc/ssl/root.pem"));

        profile.ssl.mode = SslMode::VerifyFull;
        profile.connect_timeout_ms = 0;
        let env = build_tool_env(&profile);
        assert!(
            env.iter()
                .any(|(k, v)| k == "PGSSLMODE" && v == "verify-full")
        );
        assert!(env.iter().all(|(k, _)| k != "PGCONNECT_TIMEOUT"));
        assert_eq!(ssl_mode_libpq(SslMode::VerifyCa), "verify-ca");
        assert_eq!(ssl_mode_libpq(SslMode::Require), "require");
    }

    #[test]
    fn restore_refuses_read_only_and_enabled_ssh_tunneled_profiles() {
        let err = validate_restore_profile(&profile(true)).unwrap_err();
        assert_eq!(err.kind_str(), "config");
        assert!(err.to_string().contains("read-only"));
        assert!(validate_restore_profile(&profile(false)).is_ok());
        // Backups are allowed on read-only profiles.
        assert!(validate_backup_profile(&profile(true)).is_ok());

        // A disabled tunnel block is ignored for backup/restore.
        let mut disabled = profile(false);
        disabled.ssh_tunnel = Some(SshTunnelConfig::default());
        assert!(validate_backup_profile(&disabled).is_ok());
        assert!(validate_restore_profile(&disabled).is_ok());

        let mut tunneled = profile(false);
        tunneled.ssh_tunnel = Some(SshTunnelConfig {
            enabled: true,
            host: "jump.example".into(),
            port: 22,
            username: "jump".into(),
            auth: db_core::SshAuthMethod::Password,
        });
        for result in [
            validate_backup_profile(&tunneled),
            validate_restore_profile(&tunneled),
        ] {
            let err = result.unwrap_err();
            assert_eq!(err.kind_str(), "unsupported");
            assert!(err.to_string().contains(
                "Backup and restore are not yet supported for connections that use an SSH tunnel."
            ));
        }

        let mut mysql = profile(false);
        mysql.kind = DbKind::MySql;
        assert_eq!(
            validate_backup_profile(&mysql).unwrap_err().kind_str(),
            "unsupported"
        );
    }

    fn tar_header(first_name: &str) -> Vec<u8> {
        let mut header = vec![0u8; 512];
        let name = first_name.as_bytes();
        header[..name.len()].copy_from_slice(name);
        header[257..262].copy_from_slice(b"ustar");
        header
    }

    #[test]
    fn classify_prefix_detects_custom_plain_and_pg_dump_tar() {
        assert_eq!(
            classify_backup_prefix(b"PGDMP").unwrap(),
            BackupFormat::Custom
        );
        assert_eq!(
            classify_backup_prefix(b"PGDMP\x01\x10").unwrap(),
            BackupFormat::Custom
        );
        assert_eq!(
            classify_backup_prefix(b"-- PostgreSQL database dump\n").unwrap(),
            BackupFormat::Plain
        );
        assert_eq!(
            classify_backup_prefix(b"--\n").unwrap(),
            BackupFormat::Plain
        );
        assert_eq!(classify_backup_prefix(b"").unwrap(), BackupFormat::Plain);
        assert_eq!(
            classify_backup_prefix(&tar_header("toc.dat")).unwrap(),
            BackupFormat::Tar
        );
    }

    #[test]
    fn classify_prefix_rejects_tar_archives_whose_first_entry_is_not_toc_dat() {
        let err = classify_backup_prefix(&tar_header("restore.sql")).unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(
            err.to_string().contains("not a pg_dump tar-format backup"),
            "unexpected message: {err}"
        );
        // Almost-ustar magic without the full offset is plain text.
        assert_eq!(
            classify_backup_prefix(b"ustar").unwrap(),
            BackupFormat::Plain
        );
    }

    #[test]
    fn default_file_name_has_timestamp_and_extension() {
        assert_eq!(format_timestamp_utc(0), "19700101_0000");
        assert_eq!(format_timestamp_utc(1_704_112_440), "20240101_1234");
        assert_eq!(
            default_backup_file_name("my app/db", BackupFormat::Custom, false, 1_704_112_440),
            "my_app_db_20240101_1234.dump"
        );
        assert_eq!(
            default_backup_file_name("postgres", BackupFormat::Plain, false, 0),
            "postgres_19700101_0000.sql"
        );
        assert_eq!(
            default_backup_file_name("postgres", BackupFormat::Plain, true, 0),
            "postgres_19700101_0000.sql.gz"
        );
        // The compressed flag only affects plain SQL output.
        assert_eq!(
            default_backup_file_name("postgres", BackupFormat::Custom, true, 0),
            "postgres_19700101_0000.dump"
        );
    }
}
