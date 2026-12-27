//! Backup/restore command logic over [`AppState`].

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::{ConnectionProfile, DbError, SecretStore};
use flate2::read::MultiGzDecoder;
use secrecy::SecretString;
use uuid::Uuid;

use crate::dto::{
    BackupFormat, BackupOptions, BackupResult, BackupToolsStatus, PickedFile, RestoreOptions,
    RestoreResult, ToolInfo,
};
use crate::error::CommandError;
use crate::state::AppState;

use super::args::{self, RestoreInput};
use super::runner::{ToolJob, run_tool_job};
use super::tools::{self, DiscoveredTools};
use super::{BackupEventSink, PickedEntry, PickedKind};

/// Number of decoded bytes inspected to detect the restore input format.
const PREFIX_SCAN_BYTES: usize = 1024;

// ---------------------------------------------------------------------------
// Tool discovery / status
// ---------------------------------------------------------------------------

/// Discover the PostgreSQL tools and probe their versions.
pub async fn tools_status(state: &AppState) -> Result<BackupToolsStatus, CommandError> {
    let configured = state.backup.settings.get()?.tools_dir;
    let found = discover(configured.as_deref());
    let (pg_dump, pg_restore, psql) = tokio::join!(
        probe_optional(found.pg_dump.as_deref()),
        probe_optional(found.pg_restore.as_deref()),
        probe_optional(found.psql.as_deref()),
    );
    Ok(BackupToolsStatus {
        tools_dir: configured.map(|dir| dir.to_string_lossy().into_owned()),
        pg_dump,
        pg_restore,
        psql,
    })
}

fn discover(configured: Option<&Path>) -> DiscoveredTools {
    let dirs = tools::candidate_dirs(configured);
    tools::discover_tools(&dirs, &|path: &Path| path.is_file())
}

fn discover_tool(state: &AppState, tool: &str) -> Result<PathBuf, CommandError> {
    let configured = state.backup.settings.get()?.tools_dir;
    let dirs = tools::candidate_dirs(configured.as_deref());
    tools::discover_tool_in_dirs(&dirs, tool, &|path: &Path| path.is_file()).ok_or_else(|| {
        DbError::Config(format!(
            "{} not found; set the PostgreSQL tools directory in Settings or install the PostgreSQL client tools",
            tools::tool_exe_name(tool)
        ))
        .into()
    })
}

async fn probe_optional(path: Option<&Path>) -> Option<ToolInfo> {
    let path = path?;
    let version = tools::probe_tool_version(path).await;
    Some(ToolInfo {
        path: path.to_string_lossy().into_owned(),
        version,
    })
}

/// Validate and persist a user-selected tools directory. The directory must
/// contain `pg_dump`.
pub async fn set_tools_dir(
    state: &AppState,
    dir: PathBuf,
) -> Result<BackupToolsStatus, CommandError> {
    if !tools::tool_in_dir(&dir, tools::PG_DUMP) {
        return Err(DbError::InvalidInput(format!(
            "the selected folder does not contain {}",
            tools::tool_exe_name(tools::PG_DUMP)
        ))
        .into());
    }
    state.backup.settings.set_tools_dir(Some(dir))?;
    tools_status(state).await
}

/// Clear the configured tools directory (fall back to auto-discovery).
pub async fn reset_tools_dir(state: &AppState) -> Result<BackupToolsStatus, CommandError> {
    state.backup.settings.set_tools_dir(None)?;
    tools_status(state).await
}

// ---------------------------------------------------------------------------
// File picking tokens
// ---------------------------------------------------------------------------

/// Default save-dialog file name for a session's database:
/// `<database>_<YYYYMMDD_HHMM>.dump` / `.sql` / `.sql.gz`. `compressed` only
/// affects plain SQL output.
pub async fn default_backup_file_name(
    state: &AppState,
    session_id: Uuid,
    format: BackupFormat,
    compressed: bool,
) -> Result<String, CommandError> {
    let profile = profile_for_session(state, session_id).await?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    Ok(args::default_backup_file_name(
        &profile.database,
        format,
        compressed,
        now,
    ))
}

/// Register a save-dialog destination and return its one-time token.
pub fn register_save(
    state: &AppState,
    path: PathBuf,
    format: BackupFormat,
    compressed: bool,
) -> Result<PickedFile, CommandError> {
    let file_name = display_file_name(&path);
    let token = state
        .backup
        .insert_picked(PickedEntry {
            path,
            kind: PickedKind::Save,
            format,
            compressed,
        })
        .map_err(CommandError::from)?;
    Ok(PickedFile {
        token,
        file_name,
        format,
        size_bytes: None,
        compressed,
    })
}

/// Read up to [`PREFIX_SCAN_BYTES`] bytes used to classify a restore source.
///
/// Gzip-compressed inputs (`1f 8b` magic) are decoded with a multi-member gzip
/// decoder first; the returned flag says whether the source is gzip-compressed.
fn read_backup_prefix(path: &Path) -> Result<(Vec<u8>, bool), DbError> {
    let mut file = std::fs::File::open(path)
        .map_err(|err| DbError::Io(format!("failed to open backup file: {err}")))?;
    let mut magic = [0u8; 4];
    let mut read = 0usize;
    while read < magic.len() {
        match file.read(&mut magic[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(DbError::Io(format!("failed to read backup file: {err}")));
            }
        }
    }

    if read >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        file.seek(SeekFrom::Start(0))
            .map_err(|err| DbError::Io(format!("failed to read backup file: {err}")))?;
        let decoder = MultiGzDecoder::new(file);
        let mut limited = decoder.take(PREFIX_SCAN_BYTES as u64);
        let mut prefix = Vec::with_capacity(PREFIX_SCAN_BYTES);
        limited.read_to_end(&mut prefix).map_err(|err| {
            DbError::InvalidInput(format!("failed to decompress gzip backup file: {err}"))
        })?;
        return Ok((prefix, true));
    }

    let mut prefix = Vec::with_capacity(PREFIX_SCAN_BYTES);
    prefix.extend_from_slice(&magic[..read]);
    if prefix.len() < PREFIX_SCAN_BYTES {
        let remaining = (PREFIX_SCAN_BYTES - prefix.len()) as u64;
        file.take(remaining)
            .read_to_end(&mut prefix)
            .map_err(|err| DbError::Io(format!("failed to read backup file: {err}")))?;
    }
    Ok((prefix, false))
}

/// Register an open-dialog restore source after detecting its format from the
/// decoded prefix: `PGDMP` → custom, tar header with `toc.dat` as first entry
/// → pg_dump tar format, anything else → plain SQL. Gzip-compressed inputs are
/// accepted and flagged as `compressed`. Directories must be picked through
/// the folder dialog ([`register_restore_dir`]); zip archives and tarballs of
/// directory dumps are rejected.
pub fn register_restore(state: &AppState, path: PathBuf) -> Result<PickedFile, CommandError> {
    let metadata = std::fs::metadata(&path)
        .map_err(|err| DbError::Io(format!("failed to read backup file info: {err}")))?;
    if metadata.is_dir() {
        return Err(DbError::InvalidInput(
            "use 'Choose folder' for directory-format backups".into(),
        )
        .into());
    }
    if !metadata.is_file() {
        return Err(DbError::InvalidInput("the selected path is not a file".into()).into());
    }

    let (prefix, compressed) = read_backup_prefix(&path)?;
    if prefix.starts_with(b"PK\x03\x04") {
        return Err(DbError::InvalidInput(
            "zip archives are not supported; extract the archive first".into(),
        )
        .into());
    }

    let format = args::classify_backup_prefix(&prefix)?;
    let file_name = display_file_name(&path);
    let token = state
        .backup
        .insert_picked(PickedEntry {
            path,
            kind: PickedKind::Restore,
            format,
            compressed,
        })
        .map_err(CommandError::from)?;
    Ok(PickedFile {
        token,
        file_name,
        format,
        size_bytes: Some(metadata.len()),
        compressed,
    })
}

/// Register a folder picked as a pg_dump directory-format restore source. The
/// folder must contain a regular file `toc.dat`.
pub fn register_restore_dir(state: &AppState, path: PathBuf) -> Result<PickedFile, CommandError> {
    let metadata = std::fs::metadata(&path)
        .map_err(|err| DbError::Io(format!("failed to read backup folder info: {err}")))?;
    if !metadata.is_dir() {
        return Err(DbError::InvalidInput("the selected path is not a folder".into()).into());
    }

    let toc = path.join("toc.dat");
    let has_toc = std::fs::metadata(&toc)
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    if !has_toc {
        return Err(DbError::InvalidInput(
            "the selected folder is not a pg_dump directory-format backup (toc.dat missing)".into(),
        )
        .into());
    }

    let mut size_bytes: u64 = 0;
    let entries = std::fs::read_dir(&path)
        .map_err(|err| DbError::Io(format!("failed to read backup folder: {err}")))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| DbError::Io(format!("failed to read backup folder: {err}")))?;
        let file_type = entry
            .file_type()
            .map_err(|err| DbError::Io(format!("failed to read backup folder entry: {err}")))?;
        if file_type.is_file() {
            let meta = entry
                .metadata()
                .map_err(|err| DbError::Io(format!("failed to read backup folder entry: {err}")))?;
            size_bytes = size_bytes.saturating_add(meta.len());
        }
    }

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_file_name(&path));
    let token = state
        .backup
        .insert_picked(PickedEntry {
            path,
            kind: PickedKind::Restore,
            format: BackupFormat::Directory,
            compressed: false,
        })
        .map_err(CommandError::from)?;
    Ok(PickedFile {
        token,
        file_name,
        format: BackupFormat::Directory,
        size_bytes: Some(size_bytes),
        compressed: false,
    })
}

fn display_file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// Backup / restore
// ---------------------------------------------------------------------------

async fn profile_for_session(
    state: &AppState,
    session_id: Uuid,
) -> Result<ConnectionProfile, CommandError> {
    let profile_id = {
        let guard = state.sessions.read().await;
        guard
            .get(&session_id)
            .map(|entry| entry.profile_id)
            .ok_or(CommandError::SessionNotFound)?
    };
    state
        .profiles
        .get(profile_id)?
        .ok_or(CommandError::ProfileNotFound)
}

async fn secret_get(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<Option<SecretString>, CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.get(profile_id))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

/// Run `pg_dump` into the picked save path.
pub async fn create_backup(
    state: &AppState,
    session_id: Uuid,
    token: Uuid,
    options: BackupOptions,
    sink: Arc<dyn BackupEventSink>,
) -> Result<BackupResult, CommandError> {
    let profile = profile_for_session(state, session_id).await?;
    args::validate_backup_profile(&profile)?;
    if options.compression.is_some_and(|level| level > 9) {
        return Err(
            DbError::InvalidInput("compression level must be between 0 and 9".into()).into(),
        );
    }
    if !matches!(options.format, BackupFormat::Custom | BackupFormat::Plain) {
        return Err(
            DbError::InvalidInput("only custom and plain backups are supported".into()).into(),
        );
    }
    let expected_gzip = args::backup_is_gzip_output(&options);
    let entry = state.backup.peek_picked(token, PickedKind::Save)?;
    if entry.compressed != expected_gzip {
        return Err(DbError::InvalidInput(
            "the save destination does not match the compression setting; choose the destination again"
                .into(),
        )
        .into());
    }
    let picked = state.backup.take_picked(token, PickedKind::Save)?;
    let tool_path = discover_tool(state, tools::PG_DUMP)?;
    let password = secret_get(&state.secrets, profile.id).await?;

    let tool_args = args::build_backup_args(&profile, &picked.path, &options);
    let env = args::build_tool_env(&profile);

    let outcome = run_tool_job(
        state,
        ToolJob {
            tool_name: tools::PG_DUMP,
            tool_path: &tool_path,
            args: &tool_args,
            env: &env,
            password: password.as_ref(),
            output_to_delete_on_failure: Some(&picked.path),
            stdin_gzip: None,
            sink,
        },
    )
    .await?;

    let bytes = std::fs::metadata(&picked.path)
        .map(|metadata| metadata.len())
        .map_err(|err| DbError::Io(format!("failed to read backup file size: {err}")))?;

    Ok(BackupResult {
        path: picked.path.to_string_lossy().into_owned(),
        bytes,
        duration_ms: outcome.duration_ms,
        warnings: outcome.warnings,
    })
}

/// Restore a picked backup source with `pg_restore` (custom, tar and
/// directory formats) or `psql` (plain SQL). Gzip-compressed sources are
/// decompressed and streamed into the tool's stdin. Refused for read-only
/// profiles.
pub async fn restore_backup(
    state: &AppState,
    session_id: Uuid,
    token: Uuid,
    options: RestoreOptions,
    sink: Arc<dyn BackupEventSink>,
) -> Result<RestoreResult, CommandError> {
    let profile = profile_for_session(state, session_id).await?;
    args::validate_restore_profile(&profile)?;
    let picked = state.backup.take_picked(token, PickedKind::Restore)?;
    let tool_name = match picked.format {
        BackupFormat::Plain => tools::PSQL,
        BackupFormat::Custom | BackupFormat::Tar | BackupFormat::Directory => tools::PG_RESTORE,
    };
    let tool_path = discover_tool(state, tool_name)?;
    let password = secret_get(&state.secrets, profile.id).await?;

    let (input, stdin_gzip) = if picked.compressed {
        (RestoreInput::Stdin, Some(picked.path.as_path()))
    } else {
        (RestoreInput::Path(picked.path.as_path()), None)
    };
    let tool_args = args::build_restore_args(&profile, input, picked.format, &options);
    let env = args::build_tool_env(&profile);

    let outcome = run_tool_job(
        state,
        ToolJob {
            tool_name,
            tool_path: &tool_path,
            args: &tool_args,
            env: &env,
            password: password.as_ref(),
            output_to_delete_on_failure: None,
            stdin_gzip,
            sink,
        },
    )
    .await?;

    Ok(RestoreResult {
        path: picked.path.to_string_lossy().into_owned(),
        duration_ms: outcome.duration_ms,
        warnings: outcome.warnings,
    })
}

/// Cancel a running backup/restore job (kills the child process).
pub fn cancel_backup(state: &AppState, job_id: Uuid) -> Result<(), CommandError> {
    state.backup.cancel_job(job_id)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::dto::{BackupContent, BackupEvent};
    use crate::service;
    use crate::test_support::{fixture, test_profile};

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<BackupEvent>>,
    }

    impl BackupEventSink for RecordingSink {
        fn emit(&self, event: BackupEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn tar_header(first_name: &str) -> Vec<u8> {
        let mut header = vec![0u8; 512];
        let name = first_name.as_bytes();
        header[..name.len()].copy_from_slice(name);
        header[257..262].copy_from_slice(b"ustar");
        header
    }

    #[tokio::test]
    async fn set_tools_dir_validates_pg_dump_and_persists() {
        let fx = fixture();
        let empty = fx.dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err = set_tools_dir(&fx.state, empty).await.unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(fx.state.backup.settings.get().unwrap().tools_dir.is_none());

        let tools_dir = fx.dir.path().join("pg-tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::write(tools_dir.join(tools::tool_exe_name("pg_dump")), b"fake").unwrap();

        let status = set_tools_dir(&fx.state, tools_dir.clone()).await.unwrap();
        assert_eq!(
            status.tools_dir.as_deref(),
            Some(tools_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            fx.state.backup.settings.get().unwrap().tools_dir,
            Some(tools_dir.clone())
        );
        // Persisted to backup.json in the fixture config dir.
        let reloaded =
            crate::backup::BackupSettingsStore::load(fx.dir.path().join("backup.json")).unwrap();
        assert_eq!(reloaded.get().unwrap().tools_dir, Some(tools_dir));

        let status = reset_tools_dir(&fx.state).await.unwrap();
        assert!(status.tools_dir.is_none());
        assert!(fx.state.backup.settings.get().unwrap().tools_dir.is_none());
    }

    #[test]
    fn picked_tokens_are_one_time_and_kind_checked() {
        let fx = fixture();
        let custom = fx.dir.path().join("a.dump");
        std::fs::write(&custom, b"PGDMP\x01\x02rest").unwrap();
        let picked = register_restore(&fx.state, custom.clone()).unwrap();
        assert_eq!(picked.format, BackupFormat::Custom);
        assert_eq!(picked.file_name, "a.dump");
        assert_eq!(picked.size_bytes, Some(custom.metadata().unwrap().len()));
        assert!(!picked.compressed);

        // Wrong kind does not consume the token.
        let err = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Save)
            .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Restore)
            .unwrap();
        assert_eq!(entry.path, custom);
        assert_eq!(entry.format, BackupFormat::Custom);
        assert!(!entry.compressed);

        // Consumed: second use fails.
        let err = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Restore)
            .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");

        // Plain SQL detection.
        let plain = fx.dir.path().join("b.sql");
        std::fs::write(&plain, b"-- sql dump\n").unwrap();
        let picked = register_restore(&fx.state, plain).unwrap();
        assert_eq!(picked.format, BackupFormat::Plain);
        assert!(!picked.compressed);

        // Folders are handled by the folder command, not the file command.
        let sub = fx.dir.path().join("dir");
        std::fs::create_dir_all(&sub).unwrap();
        let err = register_restore(&fx.state, sub).unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(err.to_string().contains("Choose folder"));

        // Zip archives are rejected.
        let zip = fx.dir.path().join("archive.zip");
        std::fs::write(&zip, b"PK\x03\x04rest").unwrap();
        let err = register_restore(&fx.state, zip).unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(err.to_string().contains("zip archives are not supported"));

        // A tar archive whose first entry is not toc.dat is rejected.
        let tar = fx.dir.path().join("c.tar");
        std::fs::write(&tar, tar_header("restore.sql")).unwrap();
        let err = register_restore(&fx.state, tar).unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(err.to_string().contains("not a pg_dump tar-format backup"));
    }

    #[test]
    fn register_restore_detects_tar_and_gzip_inputs() {
        let fx = fixture();

        let tar = fx.dir.path().join("dump.tar");
        std::fs::write(&tar, tar_header("toc.dat")).unwrap();
        let picked = register_restore(&fx.state, tar.clone()).unwrap();
        assert_eq!(picked.format, BackupFormat::Tar);
        assert_eq!(picked.file_name, "dump.tar");
        assert_eq!(picked.size_bytes, Some(tar.metadata().unwrap().len()));
        assert!(!picked.compressed);
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Restore)
            .unwrap();
        assert_eq!(entry.format, BackupFormat::Tar);
        assert!(!entry.compressed);

        let sql_gz = fx.dir.path().join("dump.sql.gz");
        std::fs::write(&sql_gz, gzip_bytes(b"-- sql dump\nSELECT 1;\n")).unwrap();
        let picked = register_restore(&fx.state, sql_gz).unwrap();
        assert_eq!(picked.format, BackupFormat::Plain);
        assert_eq!(picked.file_name, "dump.sql.gz");
        assert!(picked.compressed);

        let dump_gz = fx.dir.path().join("dump.dump.gz");
        std::fs::write(&dump_gz, gzip_bytes(b"PGDMP\x01\x10rest")).unwrap();
        let picked = register_restore(&fx.state, dump_gz).unwrap();
        assert_eq!(picked.format, BackupFormat::Custom);
        assert!(picked.compressed);
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Restore)
            .unwrap();
        assert_eq!(entry.format, BackupFormat::Custom);
        assert!(entry.compressed);

        let tar_gz = fx.dir.path().join("dump.tar.gz");
        std::fs::write(&tar_gz, gzip_bytes(&tar_header("toc.dat"))).unwrap();
        let picked = register_restore(&fx.state, tar_gz).unwrap();
        assert_eq!(picked.format, BackupFormat::Tar);
        assert_eq!(picked.file_name, "dump.tar.gz");
        assert!(picked.compressed);
    }

    #[test]
    fn register_restore_dir_requires_toc_dat_and_sums_file_sizes() {
        let fx = fixture();
        let dir = fx.dir.path().join("dumpdir");
        std::fs::create_dir_all(&dir).unwrap();

        let err = register_restore_dir(&fx.state, dir.clone()).unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(err.to_string().contains("toc.dat missing"));

        // toc.dat must be a regular file, not a directory.
        std::fs::create_dir_all(dir.join("toc.dat")).unwrap();
        let err = register_restore_dir(&fx.state, dir.clone()).unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        std::fs::remove_dir(dir.join("toc.dat")).unwrap();

        std::fs::write(dir.join("toc.dat"), b"toc").unwrap();
        std::fs::write(dir.join("data.dat"), vec![0u8; 100]).unwrap();
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested").join("big.bin"), vec![0u8; 5000]).unwrap();

        let picked = register_restore_dir(&fx.state, dir.clone()).unwrap();
        assert_eq!(picked.format, BackupFormat::Directory);
        assert_eq!(picked.file_name, "dumpdir");
        assert_eq!(picked.size_bytes, Some(103));
        assert!(!picked.compressed);
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Restore)
            .unwrap();
        assert_eq!(entry.path, dir);
        assert_eq!(entry.format, BackupFormat::Directory);
        assert!(!entry.compressed);

        let file = fx.dir.path().join("not_a_folder");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            register_restore_dir(&fx.state, file)
                .unwrap_err()
                .kind_str(),
            "invalidInput"
        );
    }

    #[tokio::test]
    async fn create_backup_rejects_restore_only_formats_without_consuming_token() {
        let fx = fixture();
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "local"),
            crate::dto::PasswordUpdate::Keep,
            crate::dto::PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = service::session_connect(&fx.state, saved.id).await.unwrap();

        for format in [BackupFormat::Tar, BackupFormat::Directory] {
            let path = fx.dir.path().join("out");
            let picked = register_save(&fx.state, path, format, false).unwrap();
            assert!(!picked.compressed);
            let sink = Arc::new(RecordingSink::default());
            let err = create_backup(
                &fx.state,
                info.session_id,
                picked.token,
                BackupOptions {
                    format,
                    schemas: Vec::new(),
                    content: BackupContent::All,
                    no_owner: false,
                    no_privileges: false,
                    compression: None,
                },
                sink,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind_str(), "invalidInput");
            assert!(
                err.to_string()
                    .contains("only custom and plain backups are supported")
            );
            // Token was not consumed.
            let entry = fx
                .state
                .backup
                .take_picked(picked.token, PickedKind::Save)
                .unwrap();
            assert_eq!(entry.format, format);
            assert!(!entry.compressed);
        }
    }

    #[tokio::test]
    async fn restore_refuses_read_only_profile_before_consuming_token() {
        let fx = fixture();
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "ro"),
            crate::dto::PasswordUpdate::Keep,
            crate::dto::PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = service::session_connect(&fx.state, saved.id).await.unwrap();

        let file = fx.dir.path().join("backup.dump");
        std::fs::write(&file, b"PGDMP\x01").unwrap();
        let picked = register_restore(&fx.state, file).unwrap();

        let sink = Arc::new(RecordingSink::default());
        let err = restore_backup(
            &fx.state,
            info.session_id,
            picked.token,
            RestoreOptions {
                clean: true,
                no_owner: false,
                single_transaction: true,
                exit_on_error: true,
            },
            sink.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "config");
        assert!(err.to_string().contains("read-only"));
        // No process was started, so no events were emitted.
        assert!(sink.events.lock().unwrap().is_empty());
        // Token was not consumed on validation failure.
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Restore)
            .unwrap();
        assert_eq!(entry.format, BackupFormat::Custom);
    }

    #[tokio::test]
    async fn create_backup_rejects_invalid_token() {
        let fx = fixture();
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "ro"),
            crate::dto::PasswordUpdate::Keep,
            crate::dto::PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = service::session_connect(&fx.state, saved.id).await.unwrap();
        let sink = Arc::new(RecordingSink::default());
        let err = create_backup(
            &fx.state,
            info.session_id,
            Uuid::new_v4(),
            BackupOptions {
                format: BackupFormat::Custom,
                schemas: vec!["public".into()],
                content: BackupContent::All,
                no_owner: true,
                no_privileges: false,
                compression: None,
            },
            sink,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
    }

    #[tokio::test]
    async fn create_backup_validates_compression_and_save_token_before_consuming() {
        let fx = fixture();
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "local"),
            crate::dto::PasswordUpdate::Keep,
            crate::dto::PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = service::session_connect(&fx.state, saved.id).await.unwrap();

        // Compression level out of range is rejected without consuming the token.
        let path = fx.dir.path().join("out.dump");
        let picked = register_save(&fx.state, path, BackupFormat::Custom, false).unwrap();
        let err = create_backup(
            &fx.state,
            info.session_id,
            picked.token,
            BackupOptions {
                format: BackupFormat::Custom,
                schemas: Vec::new(),
                content: BackupContent::All,
                no_owner: false,
                no_privileges: false,
                compression: Some(10),
            },
            Arc::new(RecordingSink::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(
            err.to_string()
                .contains("compression level must be between 0 and 9")
        );
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Save)
            .unwrap();
        assert_eq!(entry.format, BackupFormat::Custom);

        // Plain save token without gzip does not match compression > 0.
        let path = fx.dir.path().join("out.sql");
        let picked = register_save(&fx.state, path, BackupFormat::Plain, false).unwrap();
        let err = create_backup(
            &fx.state,
            info.session_id,
            picked.token,
            BackupOptions {
                format: BackupFormat::Plain,
                schemas: Vec::new(),
                content: BackupContent::All,
                no_owner: false,
                no_privileges: false,
                compression: Some(6),
            },
            Arc::new(RecordingSink::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(
            err.to_string()
                .contains("the save destination does not match the compression setting")
        );
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Save)
            .unwrap();
        assert_eq!(entry.format, BackupFormat::Plain);
        assert!(!entry.compressed);

        // Gzip save token does not match uncompressed settings.
        let path = fx.dir.path().join("out.sql.gz");
        let picked = register_save(&fx.state, path, BackupFormat::Plain, true).unwrap();
        assert!(picked.compressed);
        let err = create_backup(
            &fx.state,
            info.session_id,
            picked.token,
            BackupOptions {
                format: BackupFormat::Plain,
                schemas: Vec::new(),
                content: BackupContent::All,
                no_owner: false,
                no_privileges: false,
                compression: None,
            },
            Arc::new(RecordingSink::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(
            err.to_string()
                .contains("the save destination does not match the compression setting")
        );
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Save)
            .unwrap();
        assert!(entry.compressed);

        // Custom format is never gzip output, so a gzip-marked save token does
        // not match even when a compression level is set.
        let path = fx.dir.path().join("out.dump");
        let picked = register_save(&fx.state, path, BackupFormat::Custom, true).unwrap();
        let err = create_backup(
            &fx.state,
            info.session_id,
            picked.token,
            BackupOptions {
                format: BackupFormat::Custom,
                schemas: Vec::new(),
                content: BackupContent::All,
                no_owner: false,
                no_privileges: false,
                compression: Some(9),
            },
            Arc::new(RecordingSink::default()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "invalidInput");
        assert!(
            err.to_string()
                .contains("the save destination does not match the compression setting")
        );
        let entry = fx
            .state
            .backup
            .take_picked(picked.token, PickedKind::Save)
            .unwrap();
        assert!(entry.compressed);
    }

    #[tokio::test]
    async fn default_file_name_uses_session_database() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "local");
        profile.database = "shop".into();
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            crate::dto::PasswordUpdate::Keep,
            crate::dto::PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = service::session_connect(&fx.state, saved.id).await.unwrap();
        let dump =
            default_backup_file_name(&fx.state, info.session_id, BackupFormat::Custom, false)
                .await
                .unwrap();
        assert!(dump.starts_with("shop_"));
        assert!(dump.ends_with(".dump"));
        assert_eq!(
            dump.len(),
            "shop_".len() + "YYYYMMDD_HHMM".len() + ".dump".len()
        );
        let sql = default_backup_file_name(&fx.state, info.session_id, BackupFormat::Plain, false)
            .await
            .unwrap();
        assert!(sql.ends_with(".sql"));
        let sql_gz =
            default_backup_file_name(&fx.state, info.session_id, BackupFormat::Plain, true)
                .await
                .unwrap();
        assert!(sql_gz.ends_with(".sql.gz"));
        // The compressed flag only affects plain SQL.
        let dump_gz =
            default_backup_file_name(&fx.state, info.session_id, BackupFormat::Custom, true)
                .await
                .unwrap();
        assert!(dump_gz.ends_with(".dump"));
    }

    #[test]
    fn cancel_unknown_job_reports_not_found() {
        let fx = fixture();
        let err = cancel_backup(&fx.state, Uuid::new_v4()).unwrap_err();
        assert_eq!(err.kind_str(), "notFound");
    }
}
