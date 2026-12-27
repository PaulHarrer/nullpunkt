//! Driver-agnostic export writers for CSV and JSON.
//!
//! A driver streams rows into an [`ExportWriter`], which writes incrementally
//! to a synchronous [`std::io::Write`] sink. The driver calls
//! [`ExportWriter::begin`] with the column names when the first result set that
//! yields a row starts, then [`ExportWriter::write_row`] per row, and finally
//! [`ExportWriter::finish`].
//!
//! CSV: header row from the column names; SQL `NULL` is written as an empty
//! field. JSON: a streamed array of objects (`[{"col": "val"}, ...]`), SQL
//! `NULL` as JSON `null`, all non-null values as JSON strings.
//!
//! The sink is synchronous; pass a buffered writer. Writes happen between await
//! points of the driver and do not buffer the full result set in memory.

use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::error::DbError;

/// Output format for [`crate::DbSession::export_query`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Csv,
    Json,
}

enum Inner<'a> {
    Csv {
        sink: Option<&'a mut (dyn Write + Send)>,
        // Boxed because `csv::Writer` is large; keeps the enum small.
        writer: Option<Box<csv::Writer<&'a mut (dyn Write + Send)>>>,
        columns: usize,
    },
    Json {
        sink: &'a mut (dyn Write + Send),
        columns: Vec<String>,
        started: bool,
        first_row: bool,
    },
}

/// Streaming CSV / JSON writer.
pub struct ExportWriter<'a> {
    inner: Inner<'a>,
}

impl<'a> ExportWriter<'a> {
    pub fn new(format: ExportFormat, sink: &'a mut (dyn Write + Send)) -> Self {
        let inner = match format {
            ExportFormat::Csv => Inner::Csv {
                sink: Some(sink),
                writer: None,
                columns: 0,
            },
            ExportFormat::Json => Inner::Json {
                sink,
                columns: Vec::new(),
                started: false,
                first_row: true,
            },
        };
        Self { inner }
    }

    /// Start the export with the given column names. For CSV this writes the
    /// header row; for JSON it opens the array (`[`). Calling `begin` again is
    /// a no-op, so drivers can apply a simple "first row wins" policy.
    pub fn begin(&mut self, column_names: &[String]) -> Result<(), DbError> {
        match &mut self.inner {
            Inner::Csv {
                sink,
                writer,
                columns,
            } => {
                if writer.is_some() {
                    return Ok(());
                }
                let sink = sink
                    .take()
                    .ok_or_else(|| DbError::Internal("export sink already consumed".into()))?;
                let mut csv_writer = csv::WriterBuilder::new().from_writer(sink);
                csv_writer
                    .write_record(column_names.iter().map(String::as_str))
                    .map_err(csv_err)?;
                *columns = column_names.len();
                *writer = Some(Box::new(csv_writer));
                Ok(())
            }
            Inner::Json {
                sink,
                columns,
                started,
                first_row,
            } => {
                if !*started {
                    sink.write_all(b"[").map_err(io_err)?;
                    *columns = column_names.to_vec();
                    *started = true;
                    *first_row = true;
                }
                Ok(())
            }
        }
    }

    /// Whether [`begin`](Self::begin) has been called.
    pub fn is_started(&self) -> bool {
        match &self.inner {
            Inner::Csv { writer, .. } => writer.is_some(),
            Inner::Json { started, .. } => *started,
        }
    }

    /// Write one row. [`begin`](Self::begin) must have been called first.
    pub fn write_row(&mut self, row: &[Option<&str>]) -> Result<(), DbError> {
        match &mut self.inner {
            Inner::Csv { writer, .. } => {
                let writer = writer.as_mut().ok_or_else(|| {
                    DbError::Internal("export row written before export header".into())
                })?;
                writer
                    .write_record(row.iter().map(|cell| cell.unwrap_or("")))
                    .map_err(csv_err)
            }
            Inner::Json {
                sink,
                columns,
                started,
                first_row,
            } => {
                if !*started {
                    return Err(DbError::Internal(
                        "export row written before export header".into(),
                    ));
                }
                if *first_row {
                    *first_row = false;
                } else {
                    sink.write_all(b",").map_err(io_err)?;
                }
                sink.write_all(b"{").map_err(io_err)?;
                for (i, column) in columns.iter().enumerate() {
                    if i > 0 {
                        sink.write_all(b",").map_err(io_err)?;
                    }
                    write_json_string(sink, column)?;
                    sink.write_all(b":").map_err(io_err)?;
                    match row.get(i).copied().flatten() {
                        Some(value) => write_json_string(sink, value)?,
                        None => sink.write_all(b"null").map_err(io_err)?,
                    }
                }
                sink.write_all(b"}").map_err(io_err)
            }
        }
    }

    /// Finish the export, close the JSON array (or write `[]` if no row was
    /// ever written), flush, and return the underlying sink borrow ends here.
    pub fn finish(self) -> Result<(), DbError> {
        match self.inner {
            Inner::Csv { writer, .. } => {
                if let Some(mut writer) = writer {
                    writer.flush().map_err(io_err)?;
                }
                Ok(())
            }
            Inner::Json { sink, started, .. } => {
                if started {
                    sink.write_all(b"]").map_err(io_err)?;
                } else {
                    sink.write_all(b"[]").map_err(io_err)?;
                }
                sink.flush().map_err(io_err)
            }
        }
    }
}

fn write_json_string(sink: &mut (dyn Write + Send), value: &str) -> Result<(), DbError> {
    serde_json::to_writer(&mut *sink, value).map_err(json_err)
}

fn io_err(err: std::io::Error) -> DbError {
    DbError::Io(err.to_string())
}

fn json_err(err: serde_json::Error) -> DbError {
    DbError::Io(err.to_string())
}

fn csv_err(err: csv::Error) -> DbError {
    DbError::Io(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export(format: ExportFormat, columns: &[String], rows: &[Vec<Option<&str>>]) -> String {
        let mut buffer: Vec<u8> = Vec::new();
        {
            let mut writer = ExportWriter::new(format, &mut buffer);
            if !columns.is_empty() {
                writer.begin(columns).unwrap();
                for row in rows {
                    writer.write_row(row).unwrap();
                }
            }
            writer.finish().unwrap();
        }
        String::from_utf8(buffer).unwrap()
    }

    #[test]
    fn csv_writes_header_and_rows_with_empty_null() {
        let columns = vec!["id".to_string(), "name".to_string(), "note".to_string()];
        let rows = vec![
            vec![Some("1"), Some("Alice"), None],
            vec![Some("2"), Some("Bob, Jr."), Some("line \"quoted\"")],
        ];
        let out = export(ExportFormat::Csv, &columns, &rows);
        assert_eq!(
            out,
            "id,name,note\n1,Alice,\n2,\"Bob, Jr.\",\"line \"\"quoted\"\"\"\n"
        );
    }

    #[test]
    fn json_writes_streamed_array_of_objects() {
        let columns = vec!["id".to_string(), "name".to_string(), "note".to_string()];
        let rows = vec![
            vec![Some("1"), Some("Alice"), None],
            vec![Some("2"), Some("Bob \"B\""), Some("a\nb")],
        ];
        let out = export(ExportFormat::Json, &columns, &rows);
        assert_eq!(
            out,
            r#"[{"id":"1","name":"Alice","note":null},{"id":"2","name":"Bob \"B\"","note":"a\nb"}]"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed.as_array().map(Vec::len), Some(2));
        assert!(parsed[0]["note"].is_null());
        assert_eq!(parsed[1]["note"], "a\nb");
    }

    #[test]
    fn json_without_rows_or_begin_writes_empty_array() {
        let out = export(ExportFormat::Json, &[], &[]);
        assert_eq!(out, "[]");
    }

    #[test]
    fn json_with_columns_but_no_rows_is_empty_array() {
        let columns = vec!["id".to_string()];
        let out = export(ExportFormat::Json, &columns, &[]);
        assert_eq!(out, "[]");
    }

    #[test]
    fn csv_with_begin_only_writes_header() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let out = export(ExportFormat::Csv, &columns, &[]);
        assert_eq!(out, "id,name\n");
    }

    #[test]
    fn write_row_before_begin_is_an_error() {
        let mut buffer: Vec<u8> = Vec::new();
        let mut writer = ExportWriter::new(ExportFormat::Json, &mut buffer);
        assert!(matches!(
            writer.write_row(&[Some("x")]),
            Err(DbError::Internal(_))
        ));
        writer.finish().unwrap();
        drop(buffer);
    }

    #[test]
    fn begin_is_idempotent_and_missing_cells_become_null() {
        let mut buffer: Vec<u8> = Vec::new();
        {
            let mut writer = ExportWriter::new(ExportFormat::Json, &mut buffer);
            writer.begin(&["a".to_string(), "b".to_string()]).unwrap();
            writer.begin(&["ignored".to_string()]).unwrap();
            writer.write_row(&[Some("only-a")]).unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(
            String::from_utf8(buffer).unwrap(),
            r#"[{"a":"only-a","b":null}]"#
        );
    }

    #[test]
    fn unicode_roundtrips_in_json() {
        let columns = vec!["grüße".to_string()];
        let rows = vec![vec![Some("äöü😀")]];
        let out = export(ExportFormat::Json, &columns, &rows);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed[0]["grüße"], "äöü😀");
    }

    #[test]
    fn export_format_serde_is_lowercase() {
        assert_eq!(
            serde_json::to_string(&ExportFormat::Csv).unwrap(),
            "\"csv\""
        );
        assert_eq!(
            serde_json::to_string(&ExportFormat::Json).unwrap(),
            "\"json\""
        );
    }
}
