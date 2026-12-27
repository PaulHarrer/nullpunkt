//! Spawns an external PostgreSQL tool and streams its output.
//!
//! The child process is spawned with `stdin` null (or piped and fed with a
//! gzip-decompressed restore source), `stdout`/`stderr` piped and read
//! line-by-line concurrently. On Windows `CREATE_NO_WINDOW` is set so no
//! console window flashes. Cancellation kills the child; a backup's partial
//! output file is removed on cancellation and on any nonzero exit.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use db_core::DbError;
use flate2::read::MultiGzDecoder;
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::dto::BackupEvent;
use crate::state::AppState;

use super::{BackupEventSink, CREATE_NO_WINDOW};

const MAX_ERROR_LINES: usize = 20;
const MAX_WARNINGS: usize = 50;
const STDIN_CHANNEL_CAPACITY: usize = 8;
const STDIN_CHUNK_BYTES: usize = 64 * 1024;

/// Outcome of a successful tool run.
pub struct JobOutcome {
    #[allow(dead_code)]
    pub job_id: Uuid,
    pub duration_ms: u64,
    pub warnings: Vec<String>,
}

/// Description of one external tool run.
pub struct ToolJob<'a> {
    pub tool_name: &'a str,
    pub tool_path: &'a Path,
    pub args: &'a [OsString],
    pub env: &'a [(String, String)],
    /// Passed to the child **only** through the `PGPASSWORD` environment
    /// variable; never logged, never placed in `args`, never in errors.
    pub password: Option<&'a SecretString>,
    /// Partial backup file removed on failure and cancellation.
    pub output_to_delete_on_failure: Option<&'a Path>,
    /// When set, the gzip-compressed file is decompressed and streamed into
    /// the child's stdin, which is closed at EOF.
    pub stdin_gzip: Option<&'a Path>,
    pub sink: Arc<dyn BackupEventSink>,
}

struct JobGuard<'a> {
    state: &'a AppState,
    job_id: Uuid,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        self.state.backup.unregister_job(self.job_id);
    }
}

/// Run a tool to completion, emitting [`BackupEvent`]s to `sink`.
///
/// `job.password` is passed to the child **only** through the `PGPASSWORD`
/// environment variable and is never logged, never placed in `job.args`, and
/// never included in errors.
pub async fn run_tool_job(state: &AppState, job: ToolJob<'_>) -> Result<JobOutcome, DbError> {
    let started = Instant::now();
    let ToolJob {
        tool_name,
        tool_path,
        args,
        env,
        password,
        output_to_delete_on_failure,
        stdin_gzip,
        sink,
    } = job;

    let mut cmd = tokio::process::Command::new(tool_path);
    cmd.args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    if let Some(secret) = password {
        cmd.env("PGPASSWORD", secret.expose_secret());
    }
    // Avoid a stray password file silently winning over the keyring secret.
    cmd.env_remove("PGPASSFILE");
    cmd.stdin(if stdin_gzip.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|err| DbError::Io(format!("failed to launch {tool_name}: {err}")))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin = child.stdin.take();
    let mut stdin_task = stdin_gzip.map(|path| {
        let path = path.to_path_buf();
        tokio::spawn(async move {
            let Some(stdin) = stdin else {
                return Ok(());
            };
            let file = std::fs::File::open(&path)
                .map_err(|err| DbError::Io(format!("failed to decompress backup: {err}")))?;
            let decoder = MultiGzDecoder::new(file);
            feed_gzip_reader(decoder, stdin).await
        })
    });

    let job_id = Uuid::new_v4();
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    state.backup.register_job(job_id, cancel_tx)?;
    let guard = JobGuard { state, job_id };

    sink.emit(BackupEvent::Started { job_id });

    let stdout_task = tokio::spawn(pump_stream(stdout, Arc::clone(&sink)));
    let stderr_task = tokio::spawn(pump_stream(stderr, Arc::clone(&sink)));

    let mut cancelled = false;
    let status = tokio::select! {
        result = child.wait() => result
            .map_err(|err| DbError::Io(format!("failed to wait for {tool_name}: {err}")))?,
        signal = &mut cancel_rx => {
            match signal {
                Ok(()) => {
                    cancelled = true;
                    let _ = child.kill().await;
                    child.wait().await.map_err(|err| {
                        DbError::Io(format!("failed to stop {tool_name}: {err}"))
                    })?
                }
                Err(_) => child.wait().await.map_err(|err| {
                    DbError::Io(format!("failed to wait for {tool_name}: {err}"))
                })?,
            }
        }
    };

    if cancelled && let Some(task) = stdin_task.take() {
        task.abort();
        let _ = task.await;
    }

    let _stdout_summary = stdout_task.await.unwrap_or_default();
    let stderr_summary = stderr_task.await.unwrap_or_default();
    let stdin_result = match stdin_task.take() {
        Some(task) => Some(task.await.unwrap_or_else(|err| {
            Err(DbError::Internal(format!(
                "backup input feeder task failed: {err}"
            )))
        })),
        None => None,
    };

    let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    drop(guard);
    sink.emit(BackupEvent::Finished);

    if cancelled {
        if let Some(path) = output_to_delete_on_failure {
            let _ = std::fs::remove_file(path);
        }
        return Err(DbError::Cancelled);
    }

    if !status.success() {
        if let Some(path) = output_to_delete_on_failure {
            let _ = std::fs::remove_file(path);
        }
        let code = status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "terminated by signal".into());
        let mut message = format!("{tool_name} exited with status {code}");
        if !stderr_summary.last_lines.is_empty() {
            message.push_str(":\n");
            let tail: Vec<&str> = stderr_summary
                .last_lines
                .iter()
                .map(String::as_str)
                .collect();
            message.push_str(&tail.join("\n"));
        }
        return Err(DbError::Internal(message));
    }

    // The child succeeded: a decompression/read failure while feeding stdin is
    // the only remaining error (broader pipe errors are already ignored).
    if let Some(Err(err)) = stdin_result {
        return Err(err);
    }

    Ok(JobOutcome {
        job_id,
        duration_ms,
        warnings: stderr_summary.warnings,
    })
}

/// Copy decompressed bytes from a blocking reader into an async writer over a
/// bounded channel, so blocking decompression never runs on the async runtime.
/// The writer is flushed and dropped (closing the child's stdin) on return.
///
/// A reader failure (corrupt/truncated gzip, read error) becomes
/// `DbError::Io("failed to decompress backup: ...")`. A broken pipe or closed
/// channel means the child stopped reading; that is left to the child's exit
/// status to report and is not an error here.
async fn feed_gzip_reader<R, W>(reader: R, mut writer: W) -> Result<(), DbError>
where
    R: Read + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(STDIN_CHANNEL_CAPACITY);
    let feeder = tokio::task::spawn_blocking(move || -> Result<(), DbError> {
        let mut reader = reader;
        let mut buffer = vec![0u8; STDIN_CHUNK_BYTES];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                        // Writer side stopped; the child status decides.
                        return Ok(());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(DbError::Io(format!("failed to decompress backup: {err}")));
                }
            }
        }
    });

    let mut write_error: Option<DbError> = None;
    while let Some(chunk) = rx.recv().await {
        if let Err(err) = writer.write_all(&chunk).await {
            if err.kind() != std::io::ErrorKind::BrokenPipe {
                write_error = Some(DbError::Io(format!(
                    "failed to stream backup to the tool: {err}"
                )));
            }
            break;
        }
    }
    drop(rx);
    if let Err(err) = writer.flush().await
        && write_error.is_none()
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        write_error = Some(DbError::Io(format!(
            "failed to stream backup to the tool: {err}"
        )));
    }
    drop(writer);

    let feed_result = feeder
        .await
        .map_err(|err| DbError::Internal(format!("backup input feeder task failed: {err}")))?;

    if let Some(err) = write_error {
        return Err(err);
    }
    feed_result
}

#[derive(Default)]
struct StreamSummary {
    last_lines: VecDeque<String>,
    warnings: Vec<String>,
}

impl StreamSummary {
    fn record(&mut self, line: &str) {
        if self.last_lines.len() == MAX_ERROR_LINES {
            self.last_lines.pop_front();
        }
        self.last_lines.push_back(line.to_string());
        if is_warning_line(line) && self.warnings.len() < MAX_WARNINGS {
            self.warnings.push(line.to_string());
        }
    }
}

/// Lines that look like warnings or tool errors (collected for results and
/// for the failure message tail).
pub fn is_warning_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("warning") || lower.contains("error:")
}

async fn pump_stream<R>(reader: Option<R>, sink: Arc<dyn BackupEventSink>) -> StreamSummary
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let Some(reader) = reader else {
        return StreamSummary::default();
    };
    let mut lines = BufReader::new(reader).lines();
    let mut summary = StreamSummary::default();
    while let Ok(Some(line)) = lines.next_line().await {
        summary.record(&line);
        sink.emit(BackupEvent::Log { line });
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::{Cursor, Write};
    use tokio::io::{AsyncReadExt, duplex};

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn warning_line_detection() {
        assert!(is_warning_line(
            "pg_dump: warning: there are circular foreign-key constraints"
        ));
        assert!(is_warning_line(
            "psql:dump.sql:12: ERROR:  relation \"x\" does not exist"
        ));
        assert!(!is_warning_line(
            "pg_dump: dumping contents of table \"public.users\""
        ));
    }

    #[test]
    fn stream_summary_keeps_last_twenty_lines_and_caps_warnings() {
        let mut summary = StreamSummary::default();
        for index in 0..30 {
            summary.record(&format!("line {index}"));
        }
        assert_eq!(summary.last_lines.len(), MAX_ERROR_LINES);
        assert_eq!(summary.last_lines.front().unwrap(), "line 10");
        assert_eq!(summary.last_lines.back().unwrap(), "line 29");
        assert!(summary.warnings.is_empty());
    }

    #[tokio::test]
    async fn gzip_feeder_streams_decompressed_bytes_through_duplex() {
        let payload: Vec<u8> = (0..(STDIN_CHUNK_BYTES * 2 + 123))
            .map(|index| (index % 251) as u8)
            .collect();
        let compressed = gzip_bytes(&payload);
        let (client, mut server) = duplex(64);
        let reader_task = tokio::spawn(async move {
            let mut out = Vec::new();
            server.read_to_end(&mut out).await.unwrap();
            out
        });

        let decoder = MultiGzDecoder::new(Cursor::new(compressed));
        feed_gzip_reader(decoder, client).await.unwrap();

        let out = reader_task.await.unwrap();
        assert_eq!(out, payload);
    }

    #[tokio::test]
    async fn gzip_feeder_reports_truncated_gzip() {
        let payload = vec![b'x'; STDIN_CHUNK_BYTES * 3];
        let compressed = gzip_bytes(&payload);
        let truncated = compressed[..compressed.len() / 2].to_vec();
        let (client, mut server) = duplex(1024);
        let drain = tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = server.read_to_end(&mut sink).await;
        });

        let decoder = MultiGzDecoder::new(Cursor::new(truncated));
        let err = feed_gzip_reader(decoder, client).await.unwrap_err();
        assert_eq!(err.kind_str(), "io");
        assert!(
            err.to_string().contains("failed to decompress backup"),
            "unexpected error: {err}"
        );
        drain.await.unwrap();
    }
}
