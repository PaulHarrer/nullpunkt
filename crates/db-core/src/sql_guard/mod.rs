//! SQL guardrails: statement splitting, classification, danger detection and
//! the read-only policy.
//!
//! The analysis is driver-agnostic in structure but PostgreSQL-dialect aware
//! (dollar quoting, `E'...'` strings, nested block comments, `WITH` data-modifying
//! CTEs, `EXPLAIN [ANALYZE]`, `SELECT ... INTO`, ...).
//!
//! # Security model
//!
//! * [`check_read_only`] is a *deny-by-default* allowlist: only statements
//!   classified as [`StatementKind::Read`] pass. Transaction control (`BEGIN`,
//!   `SET TRANSACTION`, `COMMIT`, ...) and session configuration (`SET`,
//!   `RESET`, `DISCARD`, `LOAD`) are rejected, so a read-only session cannot be
//!   tricked into lifting its read-only transaction state from inside SQL.
//! * [`detect_dangers`] flags destructive statements that need explicit user
//!   confirmation in read-write mode. `WHERE` detection only counts `WHERE`
//!   keywords at the statement's own parenthesis depth, never those hidden in
//!   strings, comments or subqueries.
//!
//! # MySQL version comments
//!
//! A server skips `/*!NNNNN ... */` when it is older than `NNNNN`, and MySQL
//! treats `/*M! ... */` as a plain comment. For MySQL texts containing such a
//! marker the guards therefore also evaluate every possible reading, both of
//! the whole script and of each statement as it is sent, and take the most
//! restrictive result. Statement spans include executable comments that lie
//! entirely within them. A comment straddling a `;` is trimmed from the spans,
//! so those statements are sent without their version condition.
//!
//! Both guards are a second line of defence; the PostgreSQL session itself is
//! opened with `default_transaction_read_only = on` in read-only mode, which
//! also catches writes hidden inside functions (`SELECT writing_fn()`).

pub(crate) mod lexer;

use std::collections::HashSet;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::dialect::SqlDialect;
use crate::error::DbError;
use lexer::{
    Lexed, Reading, Token, TokenKind, has_executable_marker, lex_with, mysql_readings,
    tokenize_with,
};

/// Maximum characters kept in a [`Danger::snippet`].
pub const SNIPPET_MAX_CHARS: usize = 120;

/// Byte range of one non-empty statement inside the original SQL string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatementSpan {
    pub start: usize,
    pub end: usize,
}

impl StatementSpan {
    /// The statement text (without surrounding whitespace/comments or the
    /// terminating semicolon).
    pub fn as_str<'a>(&self, sql: &'a str) -> &'a str {
        sql.get(self.start..self.end).unwrap_or_default()
    }
}

/// Coarse classification of a single SQL statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    /// Row-returning, side-effect free in intent (`SELECT`, `VALUES`, `TABLE`,
    /// `SHOW`, `EXPLAIN` without `ANALYZE`, read-only `WITH`, `EXPLAIN ANALYZE`
    /// of a read).
    Read,
    /// Potentially data- or schema-modifying statements.
    Write,
    /// `BEGIN`, `START`, `COMMIT`, `END`, `ROLLBACK`, `ABORT`, `SAVEPOINT`,
    /// `RELEASE`, `PREPARE TRANSACTION`, `COMMIT PREPARED`, ...
    Transaction,
    /// `SET`, `RESET`, `DISCARD`, `LOAD`.
    Session,
    /// Anything else (cursor statements, `PREPARE`/`EXECUTE`/`DEALLOCATE`,
    /// unknown syntax, leading parenthesis, ...). Conservatively rejected in
    /// read-only mode.
    Other,
}

/// The dangerous construct found in a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DangerKind {
    Drop,
    Truncate,
    DeleteWithoutWhere,
    UpdateWithoutWhere,
}

/// A dangerous statement that requires explicit confirmation in read-write mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Danger {
    /// Zero-based index of the statement inside the submitted SQL script.
    pub statement_index: usize,
    pub kind: DangerKind,
    /// First at most [`SNIPPET_MAX_CHARS`] characters of the statement.
    pub snippet: String,
}

/// One non-empty statement with its token range.
#[derive(Debug, Clone)]
struct Segment {
    span: StatementSpan,
    tokens: Range<usize>,
}

/// Split `sql` into its non-empty statements (byte ranges into `sql`) using
/// the PostgreSQL dialect.
///
/// Semicolons inside strings, dollar-quoted bodies, comments or parentheses do
/// not split. Empty statements and comment-only fragments are dropped.
pub fn split_statements(sql: &str) -> Vec<StatementSpan> {
    split_statements_with(sql, SqlDialect::Postgres)
}

/// Dialect-aware variant of [`split_statements`].
pub fn split_statements_with(sql: &str, dialect: SqlDialect) -> Vec<StatementSpan> {
    let lexed = lex_with(sql, dialect, Reading::RunAll);
    segment(&lexed).into_iter().map(|s| s.span).collect()
}

fn segment(lexed: &Lexed) -> Vec<Segment> {
    let tokens = &lexed.tokens;
    let mut segments = Vec::new();
    let mut first: Option<usize> = None;
    let mut last: usize = 0;
    // Comments are ordered, so one cursor serves all segments.
    let mut comments = lexed.comments.iter().peekable();
    let mut push = |lo: usize, last: usize| {
        let mut span = StatementSpan {
            start: tokens[lo].start,
            end: tokens[last].end,
        };
        // Keep the markers of executable comments lying within the statement.
        while let Some(comment) = comments.next_if(|c| c.tokens.start <= last) {
            let inside = comment.tokens.start >= lo && comment.tokens.end <= last + 1;
            if comment.closed && !comment.tokens.is_empty() && inside {
                span.start = span.start.min(comment.bytes.start);
                span.end = span.end.max(comment.bytes.end);
            }
        }
        segments.push(Segment {
            span,
            tokens: lo..last + 1,
        });
    };

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.depth == 0 && tok.is_punct(';') {
            if let Some(lo) = first.take() {
                push(lo, last);
            }
            continue;
        }
        if first.is_none() {
            first = Some(idx);
        }
        last = idx;
    }
    if let Some(lo) = first {
        push(lo, last);
    }
    segments
}

// ---------------------------------------------------------------------------
// Version-comment readings (MySQL)
// ---------------------------------------------------------------------------

fn depends_on_version(sql: &str, dialect: SqlDialect) -> bool {
    dialect == SqlDialect::MySql && has_executable_marker(sql)
}

/// Tokens and segments of MySQL `text` under each of its readings, or `None`
/// when there are too many.
fn each_reading(text: &str) -> Option<impl Iterator<Item = (Vec<Token>, Vec<Segment>)> + '_> {
    let readings = mysql_readings(text)?;
    Some(readings.into_iter().map(move |reading| {
        let lexed = lex_with(text, SqlDialect::MySql, reading);
        let segments = segment(&lexed);
        (lexed.tokens, segments)
    }))
}

/// The texts to analyse for a script: the whole of it (`None`), then each
/// statement as it is sent (`Some(index)`).
fn scopes<'a>(
    sql: &'a str,
    spans: &'a [StatementSpan],
) -> impl Iterator<Item = (Option<usize>, &'a str)> {
    let statements = spans.iter().enumerate();
    std::iter::once((None, sql)).chain(statements.map(|(i, s)| (Some(i), s.as_str(sql))))
}

/// Index of the last span starting at or before `offset`, else 0.
fn enclosing_span(spans: &[StatementSpan], offset: usize) -> usize {
    spans
        .partition_point(|s| s.start <= offset)
        .saturating_sub(1)
}

/// Classify a single SQL statement (may contain leading whitespace/comments)
/// using the PostgreSQL dialect.
pub fn classify(stmt: &str) -> StatementKind {
    classify_with(stmt, SqlDialect::Postgres)
}

/// Dialect-aware variant of [`classify`].
///
/// With MySQL version comments, a write under any reading wins, and `Read`
/// requires every reading to be at most one read.
pub fn classify_with(stmt: &str, dialect: SqlDialect) -> StatementKind {
    let tokens = tokenize_with(stmt, dialect);
    let canonical = match tokens.first() {
        Some(first) => classify_range(&tokens, 0, tokens.len(), first.depth, dialect),
        None => StatementKind::Other,
    };
    if !depends_on_version(stmt, dialect) {
        return canonical;
    }
    let mut all_read = true;
    match each_reading(stmt) {
        Some(readings) => {
            for (tokens, segments) in readings {
                all_read &= segments.len() <= 1;
                for seg in &segments {
                    match classify_segment(&tokens, seg, dialect) {
                        StatementKind::Write => return StatementKind::Write,
                        StatementKind::Read => {}
                        _ => all_read = false,
                    }
                }
            }
        }
        None => all_read = false,
    }
    match canonical {
        StatementKind::Read if !all_read => StatementKind::Other,
        kind => kind,
    }
}

fn classify_segment(tokens: &[Token], seg: &Segment, dialect: SqlDialect) -> StatementKind {
    let Range { start, end } = seg.tokens;
    match tokens.get(start) {
        Some(first) => classify_range(tokens, start, end, first.depth, dialect),
        None => StatementKind::Other,
    }
}

// ---------------------------------------------------------------------------
// Low-level helpers over token slices
// ---------------------------------------------------------------------------

fn word_at(tokens: &[Token], idx: usize, depth: u32, keyword: &str) -> bool {
    tokens
        .get(idx)
        .is_some_and(|t| t.depth == depth && t.is_word(keyword))
}

fn punct_at(tokens: &[Token], idx: usize, depth: u32, ch: char) -> bool {
    tokens
        .get(idx)
        .is_some_and(|t| t.depth == depth && t.is_punct(ch))
}

/// Given the index of an opening `(` at `depth`, return the index of its
/// matching closing `)` (which also carries `depth`), if balanced.
fn matching_paren(tokens: &[Token], open_idx: usize, hi: usize) -> Option<usize> {
    let depth = tokens.get(open_idx)?.depth;
    let mut k = open_idx + 1;
    while k < hi {
        let tok = &tokens[k];
        if tok.depth < depth {
            return None;
        }
        if tok.depth == depth && tok.is_punct(')') {
            return Some(k);
        }
        k += 1;
    }
    None
}

/// Whether a top-level (relative to `depth`) keyword appears in `lo..hi`.
fn has_top_level_word(tokens: &[Token], lo: usize, hi: usize, depth: u32, keyword: &str) -> bool {
    tokens
        .get(lo..hi)
        .unwrap_or_default()
        .iter()
        .any(|t| t.depth == depth && t.is_word(keyword))
}

pub(crate) struct WithParts {
    /// Token ranges of the CTE bodies (inside their parentheses).
    pub(crate) bodies: Vec<Range<usize>>,
    /// Index of the first token of the main statement.
    pub(crate) main_lo: usize,
}

/// Parse the `WITH [RECURSIVE] name [(cols)] AS [NOT] MATERIALIZED ( body ), ...`
/// prefix starting at `tokens[lo]` (which must be the word `WITH` at `depth`).
pub(crate) fn parse_with(tokens: &[Token], lo: usize, hi: usize, depth: u32) -> Option<WithParts> {
    if !word_at(tokens, lo, depth, "WITH") {
        return None;
    }
    let mut i = lo + 1;
    if word_at(tokens, i, depth, "RECURSIVE") {
        i += 1;
    }
    let mut bodies = Vec::new();
    loop {
        // CTE name (unquoted or quoted identifier).
        match tokens.get(i) {
            Some(t)
                if t.depth == depth
                    && (t.kind == TokenKind::Word || t.kind == TokenKind::QuotedIdent) =>
            {
                i += 1;
            }
            _ => return None,
        }
        // Optional column list.
        if punct_at(tokens, i, depth, '(') {
            let close = matching_paren(tokens, i, hi)?;
            i = close + 1;
        }
        if !word_at(tokens, i, depth, "AS") {
            return None;
        }
        i += 1;
        if word_at(tokens, i, depth, "NOT") {
            i += 1;
        }
        if word_at(tokens, i, depth, "MATERIALIZED") {
            i += 1;
        }
        if !punct_at(tokens, i, depth, '(') {
            return None;
        }
        let close = matching_paren(tokens, i, hi)?;
        if i + 1 < close {
            bodies.push(i + 1..close);
        }
        i = close + 1;
        if punct_at(tokens, i, depth, ',') {
            i += 1;
            continue;
        }
        break;
    }
    if i >= hi {
        return None;
    }
    Some(WithParts { bodies, main_lo: i })
}

/// Inspect an `EXPLAIN` statement: returns `(analyze, inner_statement_start)`.
fn explain_parts(
    tokens: &[Token],
    lo: usize,
    hi: usize,
    depth: u32,
    dialect: SqlDialect,
) -> (bool, Option<usize>) {
    let i = lo + 1;
    if i >= hi {
        return (false, None);
    }
    if word_at(tokens, i, depth, "ANALYZE") || word_at(tokens, i, depth, "ANALYSE") {
        let mut inner = i + 1;
        if dialect == SqlDialect::MySql && word_at(tokens, inner, depth, "FORMAT") {
            // MySQL: `EXPLAIN ANALYZE [FORMAT = TREE|JSON] statement`.
            inner += 1;
            if punct_at(tokens, inner, depth, '=') {
                inner += 1;
            }
            if inner < hi {
                inner += 1;
            }
        }
        return (true, (inner < hi).then_some(inner));
    }
    if punct_at(tokens, i, depth, '(') {
        let Some(close) = matching_paren(tokens, i, hi) else {
            return (false, None);
        };
        // Conservative: any ANALYZE/ANALYSE option (even `ANALYZE false`)
        // counts as executing the statement.
        let analyze = tokens
            .get(i + 1..close)
            .unwrap_or_default()
            .iter()
            .any(|t| t.is_word("ANALYZE") || t.is_word("ANALYSE"));
        let inner = close + 1;
        return (analyze, (inner < hi).then_some(inner));
    }
    (false, Some(i))
}

fn keyword_kind(keyword: &str, dialect: SqlDialect) -> StatementKind {
    match dialect {
        SqlDialect::Postgres => postgres_keyword_kind(keyword),
        SqlDialect::MySql => mysql_keyword_kind(keyword),
    }
}

fn postgres_keyword_kind(keyword: &str) -> StatementKind {
    match keyword {
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY" | "CREATE" | "ALTER" | "DROP"
        | "TRUNCATE" | "GRANT" | "REVOKE" | "COMMENT" | "VACUUM" | "ANALYZE" | "ANALYSE"
        | "REINDEX" | "CLUSTER" | "REFRESH" | "CALL" | "DO" | "LOCK" | "IMPORT" | "SECURITY"
        | "REASSIGN" | "LISTEN" | "UNLISTEN" | "NOTIFY" => StatementKind::Write,
        "BEGIN" | "START" | "COMMIT" | "END" | "ROLLBACK" | "ABORT" | "SAVEPOINT" | "RELEASE" => {
            StatementKind::Transaction
        }
        "SET" | "RESET" | "DISCARD" | "LOAD" => StatementKind::Session,
        _ => StatementKind::Other,
    }
}

fn mysql_keyword_kind(keyword: &str) -> StatementKind {
    match keyword {
        // Reads beyond SELECT/WITH/EXPLAIN (MySQL `DESCRIBE`/`DESC` alias).
        "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "DESC" | "HELP" => StatementKind::Read,
        // Writes, including administrative statements and table maintenance.
        // `CHECK`/`CHECKSUM` are conservatively treated as writes.
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD" | "CREATE" | "ALTER" | "DROP"
        | "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" | "CALL" | "DO" | "HANDLER" | "LOCK"
        | "UNLOCK" | "OPTIMIZE" | "REPAIR" | "ANALYZE" | "CHECK" | "CHECKSUM" | "FLUSH"
        | "KILL" | "INSTALL" | "UNINSTALL" | "PURGE" | "RESET" | "CHANGE" | "IMPORT" | "CACHE" => {
            StatementKind::Write
        }
        "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "XA" => {
            StatementKind::Transaction
        }
        "SET" | "USE" => StatementKind::Session,
        _ => StatementKind::Other,
    }
}

fn classify_range(
    tokens: &[Token],
    lo: usize,
    hi: usize,
    depth: u32,
    dialect: SqlDialect,
) -> StatementKind {
    let Some(first) = tokens.get(lo) else {
        return StatementKind::Other;
    };
    if lo >= hi || first.depth != depth || first.kind != TokenKind::Word {
        // Leading punctuation (`(SELECT ...)`, operators, literals) is
        // conservatively `Other`.
        return StatementKind::Other;
    }
    match first.text.as_str() {
        "WITH" => match parse_with(tokens, lo, hi, depth) {
            None => StatementKind::Other,
            Some(parts) => {
                let mut all_bodies_read = true;
                for body in parts.bodies {
                    let Some(body_first) = tokens.get(body.start) else {
                        continue;
                    };
                    let body_depth = body_first.depth;
                    match classify_range(tokens, body.start, body.end, body_depth, dialect) {
                        StatementKind::Write => return StatementKind::Write,
                        StatementKind::Read => {}
                        _ => all_bodies_read = false,
                    }
                }
                match classify_range(tokens, parts.main_lo, hi, depth, dialect) {
                    StatementKind::Write => StatementKind::Write,
                    StatementKind::Read if all_bodies_read => StatementKind::Read,
                    _ => StatementKind::Other,
                }
            }
        },
        "EXPLAIN" => {
            let (analyze, inner_lo) = explain_parts(tokens, lo, hi, depth, dialect);
            if !analyze {
                // Planning only; does not execute the inner statement.
                return StatementKind::Read;
            }
            match inner_lo.map(|i| classify_range(tokens, i, hi, depth, dialect)) {
                Some(StatementKind::Write) => StatementKind::Write,
                Some(StatementKind::Read) => StatementKind::Read,
                _ => StatementKind::Other,
            }
        }
        "SELECT" => {
            if has_top_level_word(tokens, lo + 1, hi, depth, "INTO") {
                StatementKind::Write
            } else {
                StatementKind::Read
            }
        }
        "VALUES" | "TABLE" | "SHOW" => StatementKind::Read,
        "PREPARE" => {
            // `PREPARE TRANSACTION 'gid'` is PostgreSQL transaction control;
            // `PREPARE name AS ...` prepares a statement and stays `Other`.
            if dialect == SqlDialect::Postgres && word_at(tokens, lo + 1, depth, "TRANSACTION") {
                StatementKind::Transaction
            } else {
                StatementKind::Other
            }
        }
        keyword => keyword_kind(keyword, dialect),
    }
}

// ---------------------------------------------------------------------------
// Danger detection
// ---------------------------------------------------------------------------

/// Find the first dangerous construct in the statement spanning `lo..hi`
/// (a top-level statement or a CTE body whose top-level tokens are at `depth`).
fn find_danger(
    tokens: &[Token],
    lo: usize,
    hi: usize,
    depth: u32,
    dialect: SqlDialect,
) -> Option<DangerKind> {
    let first = tokens.get(lo)?;
    if lo >= hi || first.depth != depth || first.kind != TokenKind::Word {
        return None;
    }
    match first.text.as_str() {
        "WITH" => {
            let parts = parse_with(tokens, lo, hi, depth)?;
            for body in parts.bodies {
                let bd = tokens.get(body.start)?.depth;
                if let Some(kind) = find_danger(tokens, body.start, body.end, bd, dialect) {
                    return Some(kind);
                }
            }
            find_danger(tokens, parts.main_lo, hi, depth, dialect)
        }
        "EXPLAIN" => {
            let (analyze, inner_lo) = explain_parts(tokens, lo, hi, depth, dialect);
            if !analyze {
                return None;
            }
            inner_lo.and_then(|i| find_danger(tokens, i, hi, depth, dialect))
        }
        "DROP" => Some(DangerKind::Drop),
        "TRUNCATE" => Some(DangerKind::Truncate),
        "DELETE" => {
            if has_top_level_word(tokens, lo + 1, hi, depth, "WHERE") {
                None
            } else {
                Some(DangerKind::DeleteWithoutWhere)
            }
        }
        "UPDATE" => {
            if has_top_level_word(tokens, lo + 1, hi, depth, "WHERE") {
                None
            } else {
                Some(DangerKind::UpdateWithoutWhere)
            }
        }
        _ => None,
    }
}

fn snippet(stmt: &str) -> String {
    let trimmed = stmt.trim();
    if trimmed.chars().count() <= SNIPPET_MAX_CHARS {
        trimmed.to_string()
    } else {
        trimmed.chars().take(SNIPPET_MAX_CHARS).collect()
    }
}

/// Detect statements that need explicit confirmation in read-write mode:
/// `DROP`, `TRUNCATE`, `DELETE` without `WHERE`, `UPDATE` without `WHERE`
/// (including data-modifying CTEs and `EXPLAIN ANALYZE` of such statements),
/// using the PostgreSQL dialect.
///
/// `WHERE` only counts at the statement's own parenthesis depth, so
/// `DELETE FROM t USING (SELECT * FROM x WHERE y) s` is still reported.
pub fn detect_dangers(sql: &str) -> Vec<Danger> {
    detect_dangers_with(sql, SqlDialect::Postgres)
}

/// Dialect-aware variant of [`detect_dangers`].
///
/// MySQL uses the same rules: `DROP` (including `DROP DATABASE`/`SCHEMA`),
/// `TRUNCATE`, single- and multi-table `DELETE` without `WHERE`, and `UPDATE`
/// without `WHERE`. With version comments, the dangers of every reading are
/// reported.
pub fn detect_dangers_with(sql: &str, dialect: SqlDialect) -> Vec<Danger> {
    let lexed = lex_with(sql, dialect, Reading::RunAll);
    let segments = segment(&lexed);
    let mut dangers = Vec::new();
    for (idx, seg) in segments.iter().enumerate() {
        if let Some(kind) = segment_danger(&lexed.tokens, seg, dialect) {
            dangers.push(Danger {
                statement_index: idx,
                kind,
                snippet: snippet(seg.span.as_str(sql)),
            });
        }
    }
    if !depends_on_version(sql, dialect) {
        return dangers;
    }

    let spans: Vec<StatementSpan> = segments.iter().map(|s| s.span).collect();
    let mut seen: HashSet<(usize, DangerKind)> = dangers
        .iter()
        .map(|d| (d.statement_index, d.kind))
        .collect();
    for (own, text) in scopes(sql, &spans) {
        // `offset` and `found` are relative to `text`.
        let mut report = |kind, offset, found: &str| {
            let index = own.unwrap_or_else(|| enclosing_span(&spans, offset));
            if seen.insert((index, kind)) {
                let stmt = spans.get(index).map_or(found, |s| s.as_str(sql));
                dangers.push(Danger {
                    statement_index: index,
                    kind,
                    snippet: snippet(stmt),
                });
            }
        };
        match each_reading(text) {
            Some(readings) => {
                for (tokens, segments) in readings {
                    for seg in &segments {
                        if let Some(kind) = segment_danger(&tokens, seg, dialect) {
                            report(kind, seg.span.start, seg.span.as_str(text));
                        }
                    }
                }
            }
            None => {
                for (offset, kind) in raw_dangers(text) {
                    report(kind, offset, text);
                }
            }
        }
    }
    dangers.sort_by_key(|d| d.statement_index);
    dangers
}

fn segment_danger(tokens: &[Token], seg: &Segment, dialect: SqlDialect) -> Option<DangerKind> {
    let Range { start, end } = seg.tokens;
    let depth = tokens.get(start)?.depth;
    find_danger(tokens, start, end, depth, dialect)
}

/// Fallback for texts with too many readings: every destructive keyword, even
/// in comments or strings, with its byte offset.
fn raw_dangers(text: &str) -> impl Iterator<Item = (usize, DangerKind)> + '_ {
    text.split(|c: char| !(c.is_alphabetic() || c == '_'))
        .filter_map(move |word| {
            let kind = match word.to_ascii_uppercase().as_str() {
                "DROP" => DangerKind::Drop,
                "TRUNCATE" => DangerKind::Truncate,
                "DELETE" => DangerKind::DeleteWithoutWhere,
                "UPDATE" => DangerKind::UpdateWithoutWhere,
                _ => return None,
            };
            // `word` is a subslice of `text`.
            Some((word.as_ptr() as usize - text.as_ptr() as usize, kind))
        })
}

/// Read-only policy: every statement must classify as [`StatementKind::Read`]
/// (PostgreSQL dialect).
///
/// Returns [`DbError::ReadOnlyViolation`] naming the first offending statement
/// (zero-based index) and a human-readable reason.
pub fn check_read_only(sql: &str) -> Result<(), DbError> {
    check_read_only_with(sql, SqlDialect::Postgres)
}

/// Dialect-aware variant of [`check_read_only`].
///
/// With MySQL version comments, every reading must pass as well.
pub fn check_read_only_with(sql: &str, dialect: SqlDialect) -> Result<(), DbError> {
    let lexed = lex_with(sql, dialect, Reading::RunAll);
    let segments = segment(&lexed);
    for (idx, seg) in segments.iter().enumerate() {
        let kind = classify_segment(&lexed.tokens, seg, dialect);
        if kind == StatementKind::Read {
            continue;
        }
        let keyword = leading_keyword(&lexed.tokens, seg.tokens.start, seg.tokens.end)
            .unwrap_or_else(|| "?".to_string());
        let reason = match kind {
            StatementKind::Write => {
                format!("write statement `{keyword}` is not allowed in read-only mode")
            }
            StatementKind::Transaction => format!(
                "transaction control statement `{keyword}` is not allowed in read-only mode"
            ),
            StatementKind::Session => format!(
                "session configuration statement `{keyword}` is not allowed in read-only mode"
            ),
            _ => format!("statement `{keyword}` is not allowed in read-only mode"),
        };
        return Err(DbError::ReadOnlyViolation {
            statement_index: idx,
            reason,
        });
    }
    if !depends_on_version(sql, dialect) {
        return Ok(());
    }

    let spans: Vec<StatementSpan> = segments.iter().map(|s| s.span).collect();
    let violation = |statement_index| DbError::ReadOnlyViolation {
        statement_index,
        reason: "a version-specific comment (`/*! ... */`) makes the meaning depend on the \
                 server version, which is not allowed in read-only mode"
            .to_string(),
    };
    for (own, text) in scopes(sql, &spans) {
        let index = |offset| own.unwrap_or_else(|| enclosing_span(&spans, offset));
        let readings = each_reading(text).ok_or_else(|| violation(index(0)))?;
        for (tokens, segments) in readings {
            // A statement is sent as one text and must stay one statement.
            if own.is_some() && segments.len() > 1 {
                return Err(violation(index(0)));
            }
            for seg in &segments {
                if classify_segment(&tokens, seg, dialect) != StatementKind::Read {
                    return Err(violation(index(seg.span.start)));
                }
            }
        }
    }
    Ok(())
}

/// First keyword of a statement for diagnostics.
fn leading_keyword(tokens: &[Token], lo: usize, hi: usize) -> Option<String> {
    tokens
        .get(lo..hi)?
        .iter()
        .find(|t| t.kind == TokenKind::Word)
        .map(|t| t.text.clone())
}

/// First one or two leading keywords of `stmt` (for command-tag derivation),
/// using the PostgreSQL dialect.
#[cfg(feature = "postgres")]
pub(crate) fn leading_words(stmt: &str) -> Vec<String> {
    leading_words_with(stmt, SqlDialect::Postgres)
}

/// Dialect-aware variant of [`leading_words`].
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) fn leading_words_with(stmt: &str, dialect: SqlDialect) -> Vec<String> {
    let tokens = tokenize_with(stmt, dialect);
    tokens
        .iter()
        .filter(|t| t.kind == TokenKind::Word)
        .take(2)
        .map(|t| t.text.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use StatementKind::{Other, Read, Session, Transaction, Write};

    fn kinds_of(sql: &str) -> Vec<StatementKind> {
        split_statements(sql)
            .iter()
            .map(|s| classify(s.as_str(sql)))
            .collect()
    }

    fn danger_kinds(sql: &str) -> Vec<(usize, DangerKind)> {
        detect_dangers(sql)
            .into_iter()
            .map(|d| (d.statement_index, d.kind))
            .collect()
    }

    // ------------------------------------------------------------------ classify

    #[test]
    fn classify_basic_reads() {
        assert_eq!(classify("SELECT 1"), Read);
        assert_eq!(classify("select * from t"), Read);
        assert_eq!(classify("  -- leading comment\n SELECT 1"), Read);
        assert_eq!(classify("/* c */ SELECT 1"), Read);
        assert_eq!(classify("VALUES (1, 2)"), Read);
        assert_eq!(classify("TABLE mytab"), Read);
        assert_eq!(classify("SHOW server_version"), Read);
        assert_eq!(classify("SELECT 1 /* trailing */"), Read);
    }

    #[test]
    fn classify_explain_variants() {
        assert_eq!(classify("EXPLAIN SELECT 1"), Read);
        assert_eq!(classify("EXPLAIN (FORMAT JSON) DELETE FROM t"), Read);
        assert_eq!(classify("EXPLAIN ANALYZE SELECT 1"), Read);
        assert_eq!(classify("explain analyse select 1"), Read);
        assert_eq!(classify("EXPLAIN ANALYZE DELETE FROM t"), Write);
        assert_eq!(
            classify("EXPLAIN (ANALYZE, BUFFERS) INSERT INTO t VALUES (1)"),
            Write
        );
        assert_eq!(classify("EXPLAIN (ANALYZE false) DELETE FROM t"), Write);
        assert_eq!(
            classify("EXPLAIN (ANALYZE) WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            Write
        );
        assert_eq!(classify("EXPLAIN"), Read);
    }

    #[test]
    fn classify_with_variants() {
        assert_eq!(classify("WITH a AS (SELECT 1) SELECT * FROM a"), Read);
        assert_eq!(
            classify(
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<5) SELECT * FROM r"
            ),
            Read
        );
        assert_eq!(
            classify(
                "WITH a AS MATERIALIZED (SELECT 1), b AS NOT MATERIALIZED (SELECT 2) SELECT * FROM a"
            ),
            Read
        );
        assert_eq!(
            classify("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            Write
        );
        assert_eq!(
            classify("WITH u AS (UPDATE t SET x=1 RETURNING *) SELECT * FROM u"),
            Write
        );
        assert_eq!(
            classify("WITH a AS (SELECT 1), d AS (DELETE FROM t RETURNING *) SELECT * FROM a, d"),
            Write
        );
        assert_eq!(classify("WITH x AS (SELECT 1) DELETE FROM t"), Write);
        // PostgreSQL rejects data-modifying CTEs below the top level
        // ("WITH clause containing a data-modifying statement must be at the
        // top level"), so the outer statement stays a read: the server refuses
        // to run it, and a read-only session blocks it regardless.
        assert_eq!(
            classify(
                "SELECT * FROM (WITH y AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM y) z"
            ),
            Read
        );
        assert_eq!(
            classify("WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x"),
            Write
        );
        assert_eq!(classify("WITH broken"), Other);
        assert_eq!(classify("WITH x AS (SELECT 1)"), Other);
    }

    #[test]
    fn classify_writes() {
        assert_eq!(classify("SELECT * INTO newt FROM t"), Write);
        assert_eq!(classify("select 1 into x"), Write);
        assert_eq!(classify("INSERT INTO t VALUES (1)"), Write);
        assert_eq!(classify("UPDATE t SET a=1"), Write);
        assert_eq!(classify("DELETE FROM t"), Write);
        assert_eq!(
            classify("MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE"),
            Write
        );
        assert_eq!(classify("CREATE TABLE x (id int)"), Write);
        assert_eq!(classify("ALTER TABLE x ADD COLUMN y int"), Write);
        assert_eq!(classify("DROP TABLE x"), Write);
        assert_eq!(classify("TRUNCATE t"), Write);
        assert_eq!(classify("GRANT SELECT ON t TO u"), Write);
        assert_eq!(classify("REVOKE SELECT ON t FROM u"), Write);
        assert_eq!(classify("COPY t TO STDOUT"), Write);
        assert_eq!(classify("VACUUM t"), Write);
        assert_eq!(classify("ANALYZE t"), Write);
        assert_eq!(classify("REINDEX TABLE t"), Write);
        assert_eq!(classify("CLUSTER t"), Write);
        assert_eq!(classify("REFRESH MATERIALIZED VIEW v"), Write);
        assert_eq!(classify("CALL proc()"), Write);
        assert_eq!(classify("DO $$ BEGIN DELETE FROM t; END $$"), Write);
        assert_eq!(classify("LOCK TABLE t IN ACCESS EXCLUSIVE MODE"), Write);
        assert_eq!(classify("COMMENT ON TABLE t IS 'x'"), Write);
        assert_eq!(classify("SECURITY LABEL ON TABLE t IS 'x'"), Write);
        assert_eq!(classify("REASSIGN OWNED BY a TO b"), Write);
        assert_eq!(classify("LISTEN chan"), Write);
        assert_eq!(classify("NOTIFY chan, 'x'"), Write);
        assert_eq!(
            classify("IMPORT FOREIGN SCHEMA s FROM SERVER srv INTO public"),
            Write
        );
    }

    #[test]
    fn classify_transaction_control() {
        assert_eq!(classify("BEGIN"), Transaction);
        assert_eq!(classify("begin transaction"), Transaction);
        assert_eq!(classify("BEGIN READ WRITE"), Transaction);
        assert_eq!(classify("START TRANSACTION READ ONLY"), Transaction);
        assert_eq!(classify("COMMIT"), Transaction);
        assert_eq!(classify("END"), Transaction);
        assert_eq!(classify("ROLLBACK"), Transaction);
        assert_eq!(classify("ABORT"), Transaction);
        assert_eq!(classify("SAVEPOINT sp1"), Transaction);
        assert_eq!(classify("RELEASE SAVEPOINT sp1"), Transaction);
        assert_eq!(classify("PREPARE TRANSACTION 'gid'"), Transaction);
        assert_eq!(classify("COMMIT PREPARED 'gid'"), Transaction);
        assert_eq!(classify("ROLLBACK PREPARED 'gid'"), Transaction);
    }

    #[test]
    fn classify_session_statements() {
        assert_eq!(classify("SET default_transaction_read_only = off"), Session);
        assert_eq!(classify("SET TRANSACTION READ WRITE"), Session);
        assert_eq!(
            classify("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE"),
            Session
        );
        assert_eq!(classify("RESET ALL"), Session);
        assert_eq!(classify("DISCARD ALL"), Session);
        assert_eq!(classify("LOAD 'lib'"), Session);
    }

    #[test]
    fn classify_untrusted_others() {
        assert_eq!(classify("DECLARE c CURSOR FOR SELECT 1"), Other);
        assert_eq!(classify("FETCH ALL FROM c"), Other);
        assert_eq!(classify("CLOSE c"), Other);
        assert_eq!(classify("MOVE FORWARD 1 IN c"), Other);
        assert_eq!(classify("EXECUTE stmt"), Other);
        assert_eq!(classify("PREPARE p AS SELECT 1"), Other);
        assert_eq!(classify("DEALLOCATE p"), Other);
        assert_eq!(classify("(SELECT 1)"), Other);
        assert_eq!(classify("(SELECT 1) UNION (SELECT 2)"), Other);
        assert_eq!(classify(""), Other);
        assert_eq!(classify("   "), Other);
        assert_eq!(classify("-- just a comment"), Other);
        assert_eq!(classify("SELECT"), Read);
    }

    #[test]
    fn classify_hides_keywords_in_strings_and_comments() {
        assert_eq!(classify("SELECT 'DROP TABLE x'"), Read);
        assert_eq!(classify("SELECT 1 /* ; */"), Read);
        assert_eq!(classify("SELECT $$; DELETE FROM t; $$"), Read);
        assert_eq!(classify("SELECT $$DELETE FROM t$$"), Read);
        assert_eq!(classify("/* DELETE */ SELECT 1"), Read);
        assert_eq!(classify("SELECT'DELETE'"), Read);
    }

    // ------------------------------------------------------------ split_statements

    #[test]
    fn split_simple_statements() {
        let sql = "SELECT 1; DROP TABLE x";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].as_str(sql), "SELECT 1");
        assert_eq!(spans[1].as_str(sql), "DROP TABLE x");
    }

    #[test]
    fn split_ignores_semicolons_in_comments_strings_and_dollar_quotes() {
        let cases = [
            "/* ; */ DELETE FROM t",
            "SELECT ';DROP'",
            "SELECT $$; DROP $$",
            "SELECT $fn$ ; DROP TABLE x; $fn$",
            "SELECT E'\\'; DROP TABLE x; --'",
            "SELECT \"col;name\" FROM t",
            "SELECT 'it''s; ok'",
            "SELECT 1 /* outer /* inner ; */ still */",
        ];
        for sql in cases {
            let spans = split_statements(sql);
            assert_eq!(spans.len(), 1, "expected 1 statement for {sql:?}");
        }
    }

    #[test]
    fn split_comment_prefix_is_excluded_from_span() {
        let sql = "/* ; */ DELETE FROM t";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].as_str(sql), "DELETE FROM t");
    }

    #[test]
    fn split_e_string_ending_with_escaped_backslash_does_split() {
        let sql = r"SELECT E'\\'; DROP TABLE x";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].as_str(sql), r"SELECT E'\\'");
        assert_eq!(spans[1].as_str(sql), "DROP TABLE x");
        assert_eq!(kinds_of(sql), vec![Read, Write]);
    }

    #[test]
    fn split_dollar_quoted_bodies_and_multiple_statements() {
        let sql = "CREATE FUNCTION f() RETURNS void AS $fn$ BEGIN; DELETE FROM t; END $fn$ LANGUAGE plpgsql; SELECT 1;";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 2);
        assert!(spans[0].as_str(sql).starts_with("CREATE FUNCTION"));
        assert!(spans[0].as_str(sql).ends_with("LANGUAGE plpgsql"));
        assert_eq!(spans[1].as_str(sql), "SELECT 1");
        assert_eq!(kinds_of(sql), vec![Write, Read]);
    }

    #[test]
    fn split_two_dollar_quotes_on_one_line() {
        let sql = "SELECT $$a$$, $$b;c$$; SELECT 1";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].as_str(sql), "SELECT $$a$$, $$b;c$$");
    }

    #[test]
    fn split_parameters_do_not_start_dollar_quotes() {
        let sql = "SELECT $1; SELECT $2";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 2);
    }

    #[test]
    fn split_drops_empty_and_comment_only_statements() {
        assert!(split_statements("").is_empty());
        assert!(split_statements("   \n\t ").is_empty());
        assert!(split_statements(";;;").is_empty());
        assert!(split_statements("-- c\n/* x */").is_empty());
        assert_eq!(split_statements("SELECT 1;;; SELECT 2;").len(), 2);
    }

    #[test]
    fn split_mixed_case_and_leading_whitespace() {
        let sql = "   select 1 ;\n\t Delete From t ;  ";
        let spans = split_statements(sql);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].as_str(sql), "select 1");
        assert_eq!(spans[1].as_str(sql), "Delete From t");
        assert_eq!(kinds_of(sql), vec![Read, Write]);
    }

    #[test]
    fn split_unterminated_string_does_not_split() {
        let sql = "SELECT 'abc; DROP TABLE x";
        assert_eq!(split_statements(sql).len(), 1);
        assert_eq!(classify(sql), Read);
    }

    // ------------------------------------------------------------- check_read_only

    #[test]
    fn read_only_accepts_reads() {
        assert!(check_read_only("SELECT 1").is_ok());
        assert!(check_read_only("SELECT 1; SELECT 2; VALUES (1)").is_ok());
        assert!(check_read_only("EXPLAIN SELECT 1").is_ok());
        assert!(check_read_only("").is_ok());
        assert!(check_read_only("-- comment only").is_ok());
        assert!(check_read_only("WITH a AS (SELECT 1) SELECT * FROM a").is_ok());
        assert!(check_read_only("SELECT '; DELETE FROM t'").is_ok());
    }

    #[test]
    fn read_only_rejects_second_statement_with_index() {
        let err = check_read_only("SELECT 1; DROP TABLE x").unwrap_err();
        match err {
            DbError::ReadOnlyViolation {
                statement_index,
                reason,
            } => {
                assert_eq!(statement_index, 1);
                assert!(reason.contains("DROP"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn read_only_rejects_transaction_and_session_control() {
        let cases = [
            ("COMMIT; DELETE FROM t", 0),
            ("SELECT 1; SET default_transaction_read_only = off", 1),
            ("BEGIN READ WRITE", 0),
            ("BEGIN", 0),
            ("START TRANSACTION READ ONLY", 0),
            ("ROLLBACK", 0),
            ("SAVEPOINT s", 0),
            ("RESET ALL", 0),
            ("DISCARD ALL", 0),
            ("SET TRANSACTION READ WRITE", 0),
            ("PREPARE TRANSACTION 'g'", 0),
        ];
        for (sql, expected_idx) in cases {
            match check_read_only(sql) {
                Err(DbError::ReadOnlyViolation {
                    statement_index, ..
                }) => assert_eq!(statement_index, expected_idx, "for {sql:?}"),
                other => panic!("expected ReadOnlyViolation for {sql:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn read_only_rejects_writes_and_wrapped_writes() {
        let cases = [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "EXPLAIN ANALYZE DELETE FROM t",
            "SELECT * INTO newt FROM t",
            "DECLARE c CURSOR FOR SELECT 1",
            "FETCH ALL FROM c",
            "/* SELECT 1 */ DELETE FROM t",
            "SELECT 1; INSERT INTO t VALUES (1)",
            "DO $$ BEGIN PERFORM 1; END $$",
            "(SELECT 1)",
            "EXECUTE stmt",
        ];
        for sql in cases {
            let res = check_read_only(sql);
            assert!(
                matches!(res, Err(DbError::ReadOnlyViolation { .. })),
                "expected rejection for {sql:?}, got {res:?}"
            );
        }
    }

    // --------------------------------------------------------------- detect_dangers

    #[test]
    fn danger_drop_and_truncate() {
        assert_eq!(danger_kinds("DROP TABLE x"), vec![(0, DangerKind::Drop)]);
        assert_eq!(
            danger_kinds("drop table if exists x; truncate y"),
            vec![(0, DangerKind::Drop), (1, DangerKind::Truncate)]
        );
        assert_eq!(
            danger_kinds("TRUNCATE TABLE t"),
            vec![(0, DangerKind::Truncate)]
        );
    }

    #[test]
    fn danger_delete_without_where() {
        assert_eq!(
            danger_kinds("DELETE FROM t"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert!(danger_kinds("DELETE FROM t WHERE id = 1").is_empty());
        assert!(danger_kinds("delete from t where current of c").is_empty());
        assert!(danger_kinds("DELETE FROM t WHERE id IN (SELECT id FROM x WHERE y)").is_empty());
        assert!(danger_kinds("DELETE FROM t USING a WHERE t.id = a.id").is_empty());
        assert!(danger_kinds("DELETE FROM t WHERE (a = 1 OR b = 2)").is_empty());
    }

    #[test]
    fn danger_where_inside_subquery_does_not_count() {
        assert_eq!(
            danger_kinds("DELETE FROM t USING (SELECT * FROM x WHERE y) s"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("UPDATE t SET a = (SELECT max(x) FROM y WHERE z)"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
    }

    #[test]
    fn danger_where_hidden_in_strings_and_comments_does_not_count() {
        assert_eq!(
            danger_kinds("UPDATE t SET note = 'WHERE x'"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM t /* WHERE id=1 */"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM t -- WHERE id=1\n"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("UPDATE t SET note = $$WHERE x$$"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
    }

    #[test]
    fn danger_update_without_where() {
        assert_eq!(
            danger_kinds("UPDATE t SET a = 1"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert!(danger_kinds("UPDATE t SET a = 1 WHERE id = 1").is_empty());
    }

    #[test]
    fn danger_in_cte_and_explain_analyze() {
        assert_eq!(
            danger_kinds("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("EXPLAIN ANALYZE DELETE FROM t"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert!(danger_kinds("EXPLAIN DELETE FROM t").is_empty());
        assert!(danger_kinds("EXPLAIN (ANALYZE) UPDATE t SET a = 1 WHERE id = 1").is_empty());
        assert_eq!(
            danger_kinds("EXPLAIN (ANALYZE) UPDATE t SET a = 1"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("WITH u AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM u"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert!(
            danger_kinds("WITH d AS (DELETE FROM t WHERE id = 1 RETURNING *) SELECT * FROM d")
                .is_empty()
        );
    }

    #[test]
    fn danger_ignores_non_dangerous_and_keywords_in_strings() {
        assert!(danger_kinds("INSERT INTO t VALUES (1)").is_empty());
        assert!(danger_kinds("SELECT * FROM t WHERE x = 1").is_empty());
        assert!(danger_kinds("SELECT 1").is_empty());
        assert!(danger_kinds("SELECT 'DELETE FROM t'").is_empty());
        assert!(danger_kinds("SELECT 'DROP TABLE x'").is_empty());
        assert!(danger_kinds("DO $$ BEGIN UPDATE t SET x=1; END $$").is_empty());
        assert!(danger_kinds("").is_empty());
    }

    #[test]
    fn danger_statement_indices_and_mixed_script() {
        assert_eq!(
            danger_kinds("SELECT 1; DROP TABLE x"),
            vec![(1, DangerKind::Drop)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM a; DELETE FROM b WHERE id=1; UPDATE c SET x=1"),
            vec![
                (0, DangerKind::DeleteWithoutWhere),
                (2, DangerKind::UpdateWithoutWhere)
            ]
        );
        // Semicolons hidden in strings must not shift statement indices.
        assert_eq!(
            danger_kinds("SELECT ';'; DROP TABLE x"),
            vec![(1, DangerKind::Drop)]
        );
        assert_eq!(
            danger_kinds("SELECT $$;$$; DELETE FROM t"),
            vec![(1, DangerKind::DeleteWithoutWhere)]
        );
    }

    #[test]
    fn danger_snippet_is_trimmed_and_truncated_on_char_boundary() {
        let long = format!("DROP TABLE {}", "ä".repeat(300));
        let dangers = detect_dangers(&long);
        assert_eq!(dangers.len(), 1);
        assert_eq!(dangers[0].snippet.chars().count(), SNIPPET_MAX_CHARS);
        assert!(dangers[0].snippet.starts_with("DROP TABLE ää"));

        let with_space = "   DROP TABLE x   ";
        assert_eq!(detect_dangers(with_space)[0].snippet, "DROP TABLE x");

        let exact = format!("DROP TABLE {}", "x".repeat(SNIPPET_MAX_CHARS - 11));
        assert_eq!(
            detect_dangers(&exact)[0].snippet.chars().count(),
            SNIPPET_MAX_CHARS
        );
    }

    #[test]
    fn danger_serde_shape() {
        let d = Danger {
            statement_index: 2,
            kind: DangerKind::DeleteWithoutWhere,
            snippet: "DELETE FROM t".into(),
        };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["statementIndex"], 2);
        assert_eq!(v["kind"], "deleteWithoutWhere");
        assert_eq!(v["snippet"], "DELETE FROM t");
        let back: Danger = serde_json::from_value(v).unwrap();
        assert_eq!(back, d);
    }
}

#[cfg(test)]
mod mysql_tests {
    use super::*;
    use crate::dialect::SqlDialect;
    use StatementKind::{Other, Read, Session, Transaction, Write};

    const MYSQL: SqlDialect = SqlDialect::MySql;

    fn classify_mysql(stmt: &str) -> StatementKind {
        classify_with(stmt, MYSQL)
    }

    fn kinds_of(sql: &str) -> Vec<StatementKind> {
        split_statements_with(sql, MYSQL)
            .iter()
            .map(|span| classify_with(span.as_str(sql), MYSQL))
            .collect()
    }

    fn danger_kinds(sql: &str) -> Vec<(usize, DangerKind)> {
        detect_dangers_with(sql, MYSQL)
            .into_iter()
            .map(|d| (d.statement_index, d.kind))
            .collect()
    }

    fn read_only_err(sql: &str) -> DbError {
        check_read_only_with(sql, MYSQL)
            .expect_err(&format!("expected read-only rejection for {sql:?}"))
    }

    #[test]
    fn mysql_classify_reads() {
        for sql in [
            "SELECT 1",
            "select * from t",
            "  -- leading comment\n SELECT 1",
            "/* c */ SELECT 1",
            "SELECT 1 # trailing comment",
            "VALUES (1, 2)",
            "TABLE mytab",
            "SHOW TABLES",
            "DESCRIBE t",
            "DESC t",
            "HELP select",
            "EXPLAIN SELECT 1",
            "EXPLAIN DELETE FROM t",
            "EXPLAIN ANALYZE SELECT 1",
            "EXPLAIN ANALYZE FORMAT=JSON SELECT 1",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "SELECT `a;b` FROM t",
            "SELECT \"a; DROP TABLE x\"",
            "SELECT 'DROP TABLE x'",
        ] {
            assert_eq!(classify_mysql(sql), Read, "for {sql:?}");
        }
    }

    #[test]
    fn mysql_select_into_is_a_write() {
        assert_eq!(classify_mysql("SELECT * INTO newt FROM t"), Write);
        assert_eq!(
            classify_mysql("SELECT * INTO OUTFILE '/tmp/x' FROM t"),
            Write
        );
        assert_eq!(
            classify_mysql("SELECT * INTO DUMPFILE '/tmp/x' FROM t"),
            Write
        );
        assert_eq!(classify_mysql("SELECT 1 INTO @v"), Write);
    }

    #[test]
    fn mysql_classify_writes() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a=1",
            "DELETE FROM t",
            "REPLACE INTO t VALUES (1)",
            "LOAD DATA INFILE 'f' INTO TABLE t",
            "LOAD XML INFILE 'f' INTO TABLE t",
            "CREATE TABLE x (id int)",
            "ALTER TABLE x ADD COLUMN y int",
            "DROP TABLE x",
            "DROP DATABASE mydb",
            "DROP SCHEMA mydb",
            "TRUNCATE TABLE t",
            "RENAME TABLE a TO b",
            "GRANT SELECT ON t TO u",
            "REVOKE SELECT ON t FROM u",
            "CALL proc()",
            "DO SLEEP(1)",
            "HANDLER t OPEN",
            "LOCK TABLES t WRITE",
            "UNLOCK TABLES",
            "OPTIMIZE TABLE t",
            "REPAIR TABLE t",
            "ANALYZE TABLE t",
            "CHECK TABLE t",
            "CHECKSUM TABLE t",
            "FLUSH PRIVILEGES",
            "KILL 42",
            "INSTALL PLUGIN x SONAME 'x.so'",
            "UNINSTALL PLUGIN x",
            "PURGE BINARY LOGS BEFORE '2020-01-01'",
            "RESET MASTER",
            "CHANGE REPLICATION SOURCE TO SOURCE_HOST='h'",
            "IMPORT TABLE FROM 't.sdi'",
            "CACHE INDEX t IN k",
            "LOAD INDEX INTO CACHE t",
        ] {
            assert_eq!(classify_mysql(sql), Write, "for {sql:?}");
        }
    }

    #[test]
    fn mysql_classify_transactions_session_and_other() {
        for sql in [
            "BEGIN",
            "START TRANSACTION",
            "START TRANSACTION READ ONLY",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT sp1",
            "RELEASE SAVEPOINT sp1",
            "XA START 'x'",
        ] {
            assert_eq!(classify_mysql(sql), Transaction, "for {sql:?}");
        }
        for sql in [
            "SET autocommit = 0",
            "SET TRANSACTION READ WRITE",
            "USE mydb",
        ] {
            assert_eq!(classify_mysql(sql), Session, "for {sql:?}");
        }
        for sql in [
            "PREPARE stmt FROM 'SELECT 1'",
            "EXECUTE stmt",
            "DEALLOCATE PREPARE stmt",
            "DELIMITER ;;",
            "(SELECT 1)",
            "DELIMITER $$",
            "-- just a comment",
            "",
        ] {
            assert_eq!(classify_mysql(sql), Other, "for {sql:?}");
        }
    }

    #[test]
    fn mysql_classify_explain_analyze_variants() {
        assert_eq!(classify_mysql("EXPLAIN"), Read);
        assert_eq!(classify_mysql("EXPLAIN ANALYZE DELETE FROM t"), Write);
        assert_eq!(
            classify_mysql("EXPLAIN ANALYZE FORMAT=JSON DELETE FROM t"),
            Write
        );
        assert_eq!(
            classify_mysql("EXPLAIN ANALYZE FORMAT = TREE INSERT INTO t VALUES (1)"),
            Write
        );
        assert_eq!(
            classify_mysql("EXPLAIN ANALYZE FORMAT=JSON UPDATE t SET a=1"),
            Write
        );
        assert_eq!(classify_mysql("EXPLAIN ANALYZE FORMAT=JSON SELECT 1"), Read);
    }

    #[test]
    fn mysql_read_only_accepts_reads() {
        for sql in [
            "SELECT 1",
            "SELECT 1; SELECT 2; VALUES (1)",
            "SHOW TABLES; DESCRIBE t; DESC t; HELP select",
            "EXPLAIN SELECT 1",
            "EXPLAIN ANALYZE SELECT 1",
            "EXPLAIN ANALYZE FORMAT=JSON SELECT 1",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "SELECT '; DELETE FROM t'",
            "SELECT \"a; DROP TABLE x\"",
            "SELECT `a;b` FROM t",
            "SELECT 'it''s; ok'",
            "SELECT 1 # ; DROP TABLE x\nFROM t",
            "SELECT 1 -- ; DROP TABLE x\nFROM t",
            "SELECT 'a\\';DROP TABLE x;--'",
            "SELECT 1 /*!50000 1 */",
            "SELECT 1 /*!50000 SELECT 2 */",
        ] {
            let res = check_read_only_with(sql, MYSQL);
            assert!(
                res.is_ok(),
                "expected read-only accept for {sql:?}: {res:?}"
            );
        }
    }

    #[test]
    fn mysql_read_only_rejects_writes_and_bypass_attempts() {
        let cases: &[(&str, usize)] = &[
            ("INSERT INTO t VALUES (1)", 0),
            ("UPDATE t SET a = 1", 0),
            ("DELETE FROM t", 0),
            ("DROP TABLE t", 0),
            ("RESET MASTER", 0),
            ("FLUSH PRIVILEGES", 0),
            ("SET autocommit = 0", 0),
            ("SET TRANSACTION READ WRITE", 0),
            ("USE mydb", 0),
            ("BEGIN", 0),
            ("START TRANSACTION READ ONLY", 0),
            ("COMMIT", 0),
            ("XA START 'x'", 0),
            ("SELECT * INTO OUTFILE '/tmp/x' FROM t", 0),
            ("SELECT 1; DROP TABLE x", 1),
            ("/* SELECT 1 */ DELETE FROM t", 0),
            ("(SELECT 1)", 0),
            // Executable comments are code, not comments.
            ("SELECT 1 /*! ; DROP TABLE x */", 1),
            ("SELECT 1 /*!50000 ; DELETE FROM t */", 1),
            ("SELECT 1 /*M! ; DROP TABLE x */", 1),
            ("SELECT /*!50000 ; INSERT INTO t VALUES (1) */", 1),
            // `#` comments stop at the newline; a later `;` still splits.
            ("SELECT 1 # comment\n; DROP TABLE x", 1),
            // Non-nested block comments end at the first `*/`.
            ("SELECT 1 /* a /* b */ ; DROP TABLE x */", 1),
            // Escaped backslash ends the string, so `; DROP` is real code.
            (r"SELECT 'a\\'; DROP TABLE x", 1),
            // Backslash-escaped quote keeps `DROP` inside the string: the
            // second statement after the string is the one that is rejected.
            (r"SELECT 'a\';DROP TABLE x;--'; DELETE FROM t", 1),
            // Double-quoted string does not hide the following statement.
            ("SELECT \"a\"; DROP TABLE x", 1),
            // `E'...'` is not special in MySQL, but backslash still escapes.
            (r"SELECT E'a\\'; DROP TABLE x", 1),
        ];
        for (sql, expected_index) in cases {
            match read_only_err(sql) {
                DbError::ReadOnlyViolation {
                    statement_index, ..
                } => assert_eq!(
                    statement_index, *expected_index,
                    "wrong statement index for {sql:?}"
                ),
                other => panic!("expected ReadOnlyViolation for {sql:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn mysql_split_statements_handles_dialect_lexing() {
        // `#` hides a semicolon until the newline.
        let sql = "SELECT 1 # ; DROP TABLE x\n; DELETE FROM t";
        let spans = split_statements_with(sql, MYSQL);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].as_str(sql), "SELECT 1");
        assert_eq!(spans[1].as_str(sql), "DELETE FROM t");

        // Backtick identifiers and double-quoted strings hide semicolons.
        let sql = "SELECT `a;b`, \"c;d\" FROM t; SELECT 2";
        let spans = split_statements_with(sql, MYSQL);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].as_str(sql), "SELECT `a;b`, \"c;d\" FROM t");

        // Backslash-escaped quote hides the semicolons.
        let sql = r"SELECT 'a\';DROP TABLE x;--' ; SELECT 2";
        let spans = split_statements_with(sql, MYSQL);
        assert_eq!(spans.len(), 2);
        assert_eq!(kinds_of(sql), vec![Read, Read]);

        // Dollar quoting does not exist in MySQL, so `;` inside `$$` splits.
        let sql = "SELECT $$; DROP TABLE x; $$";
        let spans = split_statements_with(sql, MYSQL);
        assert_eq!(spans.len(), 3);
        assert_eq!(kinds_of(sql), vec![Read, Write, Other]);
    }

    #[test]
    fn mysql_danger_drop_truncate_and_drop_database() {
        assert_eq!(danger_kinds("DROP TABLE x"), vec![(0, DangerKind::Drop)]);
        assert_eq!(
            danger_kinds("DROP DATABASE mydb"),
            vec![(0, DangerKind::Drop)]
        );
        assert_eq!(
            danger_kinds("DROP SCHEMA mydb"),
            vec![(0, DangerKind::Drop)]
        );
        assert_eq!(
            danger_kinds("drop table if exists x; truncate y"),
            vec![(0, DangerKind::Drop), (1, DangerKind::Truncate)]
        );
        assert_eq!(
            danger_kinds("TRUNCATE TABLE t"),
            vec![(0, DangerKind::Truncate)]
        );
    }

    #[test]
    fn mysql_danger_delete_and_multi_table_delete_without_where() {
        assert_eq!(
            danger_kinds("DELETE FROM t"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert!(danger_kinds("DELETE FROM t WHERE id = 1").is_empty());
        assert_eq!(
            danger_kinds("DELETE t1 FROM t1 JOIN t2 ON t1.id = t2.id"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert!(
            danger_kinds("DELETE t1 FROM t1 JOIN t2 ON t1.id = t2.id WHERE t1.id = 1").is_empty()
        );
        assert_eq!(
            danger_kinds("DELETE t1, t2 FROM t1 JOIN t2 ON t1.id = t2.id"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM t1 USING t1 JOIN t2 ON t1.id = t2.id"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM t USING (SELECT * FROM x WHERE y) s"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert!(danger_kinds("DELETE FROM t WHERE id IN (SELECT id FROM x WHERE y)").is_empty());
    }

    #[test]
    fn mysql_danger_update_without_where() {
        assert_eq!(
            danger_kinds("UPDATE t SET a = 1"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert!(danger_kinds("UPDATE t SET a = 1 WHERE id = 1").is_empty());
        assert_eq!(
            danger_kinds("UPDATE t SET a = (SELECT max(x) FROM y WHERE z)"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("UPDATE t SET note = \"WHERE x\""),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("UPDATE t SET note = 'WHERE x'"),
            vec![(0, DangerKind::UpdateWithoutWhere)]
        );
    }

    #[test]
    fn mysql_danger_hides_where_in_comments_and_strings() {
        assert_eq!(
            danger_kinds("DELETE FROM t /* WHERE id=1 */"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM t # WHERE id=1\n"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("DELETE FROM t -- WHERE id=1\n"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert!(danger_kinds("SELECT 'DROP TABLE x'").is_empty());
        assert!(danger_kinds("SELECT \"DELETE FROM t\"").is_empty());
        // Without a `;` the executable comment stays part of the SELECT.
        assert!(danger_kinds("SELECT 1 /*! DROP TABLE x */").is_empty());
    }

    #[test]
    fn mysql_danger_explain_and_executable_comments() {
        assert!(danger_kinds("EXPLAIN DELETE FROM t").is_empty());
        assert_eq!(
            danger_kinds("EXPLAIN ANALYZE DELETE FROM t"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("EXPLAIN ANALYZE FORMAT=JSON DELETE FROM t"),
            vec![(0, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds("SELECT 1 /*! ; DELETE FROM t */"),
            vec![(1, DangerKind::DeleteWithoutWhere)]
        );
    }

    #[test]
    fn mysql_danger_statement_indices() {
        assert_eq!(
            danger_kinds("SELECT 1; DROP DATABASE x"),
            vec![(1, DangerKind::Drop)]
        );
        assert_eq!(
            danger_kinds("SELECT ';'; DELETE t1 FROM t1 JOIN t2 ON t1.a = t2.a"),
            vec![(1, DangerKind::DeleteWithoutWhere)]
        );
        assert_eq!(
            danger_kinds(r"SELECT 'a\';DROP TABLE x;--'; DROP DATABASE y"),
            vec![(1, DangerKind::Drop)]
        );
        assert_eq!(
            danger_kinds("SELECT 1 # ; DROP TABLE x\n; DELETE FROM t"),
            vec![(1, DangerKind::DeleteWithoutWhere)]
        );
    }

    // Version-gated comments: older servers skip the body, newer ones run it.
    // Both readings must be safe.

    #[test]
    fn mysql_read_only_rejects_statements_hidden_by_skipped_comments() {
        let accepted: Vec<&str> = [
            "SELECT 1 /*!99999 ( */ ; DROP TABLE x",
            "SELECT 1 /*M! ( */ ; DROP TABLE x",
            "SELECT 1 /*!99999 ' */ ; DROP TABLE x -- '",
            "SELECT 1 /*!99999 # */ ; DROP TABLE x",
            "SELECT 1 /*!99999 /* */ ( */ ; DROP TABLE x",
            "SELECT 1 /*! + '*/' ; DROP TABLE x -- */'",
            "/*!99999 EXPLAIN */ DELETE FROM t",
            "SELECT 1 /*!50000 ; SELECT 2 */* ' */ 3 ; DROP TABLE x -- '",
            // One statement or two, depending on the server.
            "SELECT 1 /*!99999 ( */ ; SELECT 2 /*!99999 ) */",
        ]
        .into_iter()
        .filter(|sql| check_read_only_with(sql, MYSQL).is_ok())
        .collect();
        assert!(accepted.is_empty(), "accepted as read-only: {accepted:#?}");
    }

    #[test]
    fn mysql_danger_sees_through_skipped_comments() {
        let failures: Vec<_> = [
            ("SELECT 1 /*!99999 ( */ ; DROP TABLE x", DangerKind::Drop),
            (
                "DELETE FROM t /*!99999 WHERE id=1 */",
                DangerKind::DeleteWithoutWhere,
            ),
            ("SELECT 1 /*!99999 # */ ; DROP TABLE x", DangerKind::Drop),
        ]
        .into_iter()
        .filter_map(|(sql, kind)| {
            let got = danger_kinds(sql);
            (got != [(0, kind)]).then_some((sql, got))
        })
        .collect();
        assert!(failures.is_empty(), "wrong dangers: {failures:#?}");
    }

    #[test]
    fn mysql_classify_considers_skipped_comments() {
        let failures: Vec<_> = [
            ("SELECT 1 /*!99999 ( */ ; DROP TABLE x", Write),
            ("SELECT 1 /*!99999 ( */ ; SELECT 2 /*!99999 ) */", Other),
        ]
        .into_iter()
        .filter_map(|(sql, kind)| {
            let got = classify_mysql(sql);
            (got != kind).then_some((sql, got))
        })
        .collect();
        assert!(failures.is_empty(), "wrong kinds: {failures:#?}");
    }

    #[test]
    fn mysql_split_keeps_executable_comments_whole() {
        let failures: Vec<_> = ["SELECT 1 /*!50000 1 */", "/*!99999 DROP TABLE x */"]
            .into_iter()
            .filter_map(|sql| {
                let got = split_statements_with(sql, MYSQL);
                let full = StatementSpan {
                    start: 0,
                    end: sql.len(),
                };
                (got != [full]).then_some((sql, got))
            })
            .collect();
        assert!(failures.is_empty(), "wrong spans: {failures:#?}");
    }

    // Regression guard: harmless executable comments stay usable.
    #[test]
    fn mysql_harmless_executable_comments_stay_allowed() {
        for sql in [
            "SELECT /*! SQL_NO_CACHE */ * FROM t",
            "SELECT * FROM t /*!50000 FORCE INDEX (a) */ WHERE id = 1",
            "SELECT 1 /*!50000 1 */",
            "/*!50000 SELECT 1 */",
        ] {
            assert!(check_read_only_with(sql, MYSQL).is_ok(), "{sql}");
            assert_eq!(classify_mysql(sql), Read, "{sql}");
        }
        assert!(danger_kinds("DELETE /*! QUICK */ FROM t WHERE id = 1").is_empty());
    }

    #[test]
    fn mysql_split_keeps_markers_of_a_leading_comment() {
        let sql = "/*!40101 SET NAMES utf8 */; SELECT 1";
        let spans = split_statements_with(sql, MYSQL);
        let texts: Vec<&str> = spans.iter().map(|s| s.as_str(sql)).collect();
        assert_eq!(texts, ["/*!40101 SET NAMES utf8 */", "SELECT 1"]);
    }

    // MySQL needs whitespace or a control character after `--`; `1--1` is
    // arithmetic, so what follows it is live.
    #[test]
    fn mysql_double_dash_without_whitespace_is_not_a_comment() {
        for sql in [
            "SELECT 1--1; DROP TABLE x\n+1",
            "SELECT 1--1; DROP TABLE x",
            "SELECT 1 --; DROP TABLE x",
            "SELECT 1--\u{a0}; DROP TABLE x",
        ] {
            assert!(check_read_only_with(sql, MYSQL).is_err(), "{sql:?}");
            assert_eq!(danger_kinds(sql), [(1, DangerKind::Drop)], "{sql:?}");
        }
        assert_eq!(classify_mysql("SELECT 5--1"), Read);

        for sql in [
            "SELECT 1 -- ; DROP TABLE x",
            "SELECT 1 --\t; DROP TABLE x",
            "SELECT 1 --\u{1}; DROP TABLE x",
            "SELECT 1 --- ; DROP TABLE x",
            "SELECT 1 --\n",
            "SELECT 1 --",
        ] {
            assert!(check_read_only_with(sql, MYSQL).is_ok(), "{sql:?}");
            assert!(danger_kinds(sql).is_empty(), "{sql:?}");
        }
        // PostgreSQL has no such rule.
        assert_eq!(split_statements("SELECT 1--1; DROP TABLE x").len(), 1);
    }
}
