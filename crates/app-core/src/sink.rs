//! Streaming file sink for exports.
//!
//! [`DbSession::export_query`](db_core::DbSession::export_query) takes a
//! synchronous `std::io::Write + Send` sink while running inside an async task.
//! [`FileSink`] bridges the two: `write()` calls on the async task hand chunks
//! over a bounded channel to a dedicated OS thread that owns the `File` and a
//! `BufWriter`, so disk I/O never blocks a Tokio worker thread. Memory stays
//! bounded by the channel capacity.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;

use db_core::DbError;

/// Number of buffered chunks handed between the async task and the writer
/// thread before backpressure applies.
const CHANNEL_CHUNKS: usize = 64;

struct ChannelWriter {
    tx: Option<SyncSender<Vec<u8>>>,
}

impl ChannelWriter {
    fn close(&mut self) {
        self.tx = None;
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(tx) = &self.tx else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "export writer is closed",
            ));
        };
        tx.send(buf.to_vec()).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "export writer thread stopped")
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Flushes are handled by the writer thread's BufWriter in `finish`.
        Ok(())
    }
}

/// A file sink for streaming exports.
///
/// Drop without [`finish`](Self::finish) closes the channel and detaches the
/// writer thread (it drains queued chunks and exits).
pub struct FileSink {
    writer: ChannelWriter,
    handle: Option<JoinHandle<io::Result<()>>>,
}

impl FileSink {
    /// Create (or truncate) `path` and start the background writer thread.
    pub fn create(path: &Path) -> Result<Self, DbError> {
        let file = File::create(path).map_err(|err| {
            DbError::Io(format!(
                "failed to create export file {}: {err}",
                path.display()
            ))
        })?;
        let (tx, rx) = sync_channel::<Vec<u8>>(CHANNEL_CHUNKS);
        let handle = std::thread::Builder::new()
            .name("nullpunkt-export".into())
            .spawn(move || -> io::Result<()> {
                let mut writer = BufWriter::new(file);
                for chunk in rx {
                    writer.write_all(&chunk)?;
                }
                writer.flush()
            })
            .map_err(|err| DbError::Io(format!("failed to start export writer: {err}")))?;
        Ok(Self {
            writer: ChannelWriter { tx: Some(tx) },
            handle: Some(handle),
        })
    }

    /// The synchronous sink handed to `DbSession::export_query`.
    pub fn writer(&mut self) -> &mut (dyn Write + Send) {
        &mut self.writer
    }

    /// Close the channel, wait for the writer thread to drain and flush, and
    /// report any disk error that occurred on the writer thread.
    pub fn finish(mut self) -> Result<(), DbError> {
        self.writer.close();
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(DbError::Io(format!("failed to write export file: {err}"))),
            Err(_) => Err(DbError::Internal("export writer thread panicked".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn streams_chunks_to_file_in_order() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out.csv");
        let mut sink = FileSink::create(&path).unwrap();
        sink.writer().write_all(b"id,name\n").unwrap();
        for i in 0..1000 {
            sink.writer()
                .write_all(format!("{i},row-{i}\n").as_bytes())
                .unwrap();
        }
        sink.finish().unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("id,name\n0,row-0\n"));
        assert!(content.ends_with("999,row-999\n"));
        assert_eq!(content.lines().count(), 1001);
    }

    #[test]
    fn create_fails_in_missing_directory() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("does-not-exist").join("out.csv");
        assert!(matches!(FileSink::create(&path), Err(DbError::Io(_))));
    }

    #[test]
    fn empty_finish_creates_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty.json");
        let sink = FileSink::create(&path).unwrap();
        sink.finish().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
    }
}
