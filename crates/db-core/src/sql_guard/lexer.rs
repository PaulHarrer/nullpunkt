//! A small, security-oriented SQL lexer for the PostgreSQL and MySQL dialects.
//!
//! It is intentionally *not* a full SQL parser. Its job is to make sure the
//! guardrails never see SQL keywords, semicolons or parentheses that are really
//! hidden inside comments, string literals or quoted identifiers.
//!
//! PostgreSQL syntax:
//! - `-- line comments`
//! - nested `/* block comments */`
//! - `'single quoted strings'` with `''` escapes
//! - `E'escape strings'` with backslash escapes (and `''` escapes)
//! - `"double quoted identifiers"` with `""` escapes
//! - dollar-quoted strings `$$...$$` and `$tag$...$tag$`
//! - positional parameters `$1` (which are *not* dollar-quote tags)
//!
//! MySQL syntax:
//! - `#` line comments, and `--` ones if whitespace or a control character
//!   follows the dashes
//! - non-nested `/* block comments */`
//! - executable comments `/*! ... */`, `/*!50000 ... */` and `/*M! ... */`,
//!   whose contents are lexed as ordinary SQL code. Which of them a server runs
//!   depends on its flavour and version ([`Reading`]); [`Reading::RunAll`] runs
//!   every one, [`Reading::Server`] mirrors one server's lexer
//! - `'single quoted strings'` and `"double quoted strings"` with `''`/`""`
//!   and backslash escapes
//! - `` `backtick identifiers` `` with doubled backtick escapes
//! - no dollar quoting and no `E'...'` prefix
//!
//! Both dialects track parenthesised groups (tracked through `Token::depth`).
//!
//! Unterminated strings/comments/identifiers/dollar quotes simply consume the
//! rest of the input as one opaque token, so no hidden `;` can leak out.

use std::collections::BTreeSet;
use std::ops::Range;

use crate::dialect::SqlDialect;

/// Token categories relevant for the guardrails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// Unquoted keyword or identifier. `text` is ASCII-uppercased.
    Word,
    /// Double-quoted identifier. `text` is the unescaped content.
    QuotedIdent,
    /// String literal, number or parameter (content is irrelevant).
    Literal,
    /// Punctuation / operator character, e.g. `(`, `)`, `;`, `,`, `.`.
    Punct(char),
}

/// A single lexed token with byte offsets into the source SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    /// `Word`: uppercased text; `QuotedIdent`: unescaped name; otherwise empty.
    pub text: String,
    /// Byte offset of the first byte of the token.
    pub start: usize,
    /// Byte offset one past the last byte of the token.
    pub end: usize,
    /// Parenthesis nesting depth at the token. A `(` carries the depth *outside*
    /// its group, the matching `)` carries the same outer depth, everything
    /// inside the group carries `depth + 1`.
    pub depth: u32,
}

impl Token {
    pub(crate) fn is_word(&self, keyword: &str) -> bool {
        self.kind == TokenKind::Word && self.text == keyword
    }

    pub(crate) fn is_punct(&self, ch: char) -> bool {
        self.kind == TokenKind::Punct(ch)
    }
}

/// How a server parses the version number of an executable comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavour {
    /// MySQL reading a sixth version digit.
    MySqlSixDigit,
    /// MySQL reading exactly five version digits.
    MySqlFiveDigit,
    MariaDb,
}

/// Which executable comments are treated as code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// Every executable comment runs.
    RunAll,
    /// What a server of this flavour and version runs.
    Server { flavour: Flavour, version: u32 },
}

/// An executable comment whose body was lexed as code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningComment {
    /// Byte range including both markers.
    pub bytes: Range<usize>,
    /// Range of the tokens inside the comment.
    pub tokens: Range<usize>,
    /// Whether the closing `*/` was found (before a `;` reset the state).
    pub closed: bool,
}

/// Result of [`lex_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lexed {
    pub tokens: Vec<Token>,
    /// Running comments, ordered by position and never overlapping.
    pub comments: Vec<RunningComment>,
}

const EXECUTABLE_MARKERS: [&str; 3] = ["/*!", "/*M!", "/*m!"];

/// Maximum number of distinct versions [`mysql_readings`] evaluates.
const MAX_VERSIONS: usize = 32;

/// Whether `sql` contains an executable-comment marker anywhere (even inside a
/// string).
pub(crate) fn has_executable_marker(sql: &str) -> bool {
    EXECUTABLE_MARKERS.iter().any(|m| sql.contains(m))
}

/// The readings under which `sql` can differ: [`Reading::RunAll`] plus every
/// flavour at version 0 and at each version named after a marker. `None` when
/// there are too many versions.
pub(crate) fn mysql_readings(sql: &str) -> Option<Vec<Reading>> {
    let mut readings = vec![Reading::RunAll];
    if !has_executable_marker(sql) {
        return Some(readings);
    }
    let mut versions = BTreeSet::new();
    for marker in EXECUTABLE_MARKERS {
        for (at, _) in sql.match_indices(marker) {
            let rest = &sql.as_bytes()[at + marker.len()..];
            let digits = rest.iter().take(6).take_while(|b| b.is_ascii_digit());
            let count = digits.count();
            for len in 5..=count {
                versions.insert(parse_version(&rest[..len]));
            }
        }
    }
    versions.remove(&0);
    if versions.len() > MAX_VERSIONS {
        return None;
    }
    for flavour in [
        Flavour::MySqlSixDigit,
        Flavour::MySqlFiveDigit,
        Flavour::MariaDb,
    ] {
        readings.extend(
            std::iter::once(0)
                .chain(versions.iter().copied())
                .map(|version| Reading::Server { flavour, version }),
        );
    }
    Some(readings)
}

/// Value of at most six ASCII digits.
fn parse_version(digits: &[u8]) -> u32 {
    digits
        .iter()
        .fold(0, |v, d| v * 10 + u32::from(d.wrapping_sub(b'0')))
}

fn utf8_char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else if first >= 0xC0 {
        2
    } else {
        1
    }
}

fn is_word_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn is_word_cont(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn is_dollar_tag_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn is_dollar_tag_cont(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

/// If `bytes[i]` starts a dollar-quote delimiter (`$$` or `$tag$`), return the
/// index one past the opening delimiter.
fn dollar_quote_open_end(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    let j = i + 1;
    if j >= len {
        return None;
    }
    if bytes[j] == b'$' {
        return Some(j + 1);
    }
    if !is_dollar_tag_start(bytes[j]) {
        return None;
    }
    let mut k = j + 1;
    while k < len && is_dollar_tag_cont(bytes[k]) {
        k += 1;
    }
    if k < len && bytes[k] == b'$' {
        Some(k + 1)
    } else {
        None
    }
}

/// Scan a quoted string starting at the quote at `quote_pos`, bounded by
/// `end`. `quote` is the delimiter (`'` or `"`); doubled quotes are always
/// recognised, and `backslash_escapes` enables MySQL-style `\x` escapes.
/// Returns the index one past the closing quote (or `end` when unterminated).
fn scan_quoted_end(
    bytes: &[u8],
    quote_pos: usize,
    end: usize,
    quote: u8,
    backslash_escapes: bool,
) -> usize {
    let mut i = quote_pos + 1;
    while i < end {
        let b = bytes[i];
        if backslash_escapes && b == b'\\' {
            // Skip the backslash and the escaped character (possibly multi-byte).
            i += 1;
            if i < end {
                i = (i + utf8_char_len(bytes[i])).min(end);
            }
            continue;
        }
        if b == quote {
            if i + 1 < end && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i = (i + utf8_char_len(b)).min(end);
    }
    end
}

/// Scan a quoted identifier starting at `start` (the opening quote), bounded by
/// `end`, returning the index one past the closing quote and the unescaped
/// identifier text. Doubled quote characters are unescaped.
fn scan_quoted_ident(
    sql: &str,
    bytes: &[u8],
    start: usize,
    end: usize,
    quote: u8,
    backslash_escapes: bool,
) -> (usize, String) {
    let mut i = start + 1;
    let mut text = String::new();
    while i < end {
        let b = bytes[i];
        if backslash_escapes && b == b'\\' {
            i += 1;
            if i < end {
                let stop = (i + utf8_char_len(bytes[i])).min(end);
                if let Some(ch) = sql.get(i..stop) {
                    text.push_str(ch);
                }
                i = stop;
            }
            continue;
        }
        if b == quote {
            if i + 1 < end && bytes[i + 1] == quote {
                text.push(quote as char);
                i += 2;
            } else {
                i += 1;
                break;
            }
        } else {
            let stop = (i + utf8_char_len(b)).min(end);
            if let Some(ch) = sql.get(i..stop) {
                text.push_str(ch);
            }
            i = stop;
        }
    }
    (i, text)
}

/// What a MySQL `/*` comment is under a given [`Reading`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MySqlComment {
    /// An ordinary comment; it does not nest.
    Plain,
    /// Executable comment whose body, starting at this offset, is code.
    Runs(usize),
    /// Version comment the server skips; its body starts at this offset.
    Skipped(usize),
}

/// Classify the block comment starting at `bytes[i..]`.
fn mysql_comment(bytes: &[u8], i: usize, reading: Reading) -> MySqlComment {
    let rest = bytes.get(i + 2..).unwrap_or_default();
    let (marker, after_bang) = match rest {
        [b'!', ..] => (b'!', i + 3),
        [m @ (b'M' | b'm'), b'!', ..] => (*m, i + 4),
        _ => return MySqlComment::Plain,
    };
    let digits = bytes[after_bang..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    let Reading::Server {
        flavour,
        version: server,
    } = reading
    else {
        return MySqlComment::Runs(after_bang + digits);
    };
    if marker == b'm' || (marker == b'M' && flavour != Flavour::MariaDb) {
        return MySqlComment::Plain;
    }
    if digits < 5 {
        // Too short to be a version: the digits are code.
        return MySqlComment::Runs(after_bang);
    }
    let len = if digits >= 6 && flavour != Flavour::MySqlFiveDigit {
        6
    } else {
        5
    };
    let body = after_bang + len;
    let version = parse_version(&bytes[after_bang..body]);
    // MariaDB never runs `/*!` comments meant for MySQL 5.7 and later.
    let mysql_only =
        flavour == Flavour::MariaDb && marker == b'!' && (50700..=99999).contains(&version);
    if version <= server && !mysql_only {
        MySqlComment::Runs(body)
    } else {
        MySqlComment::Skipped(body)
    }
}

/// Index just past the `*/` closing a comment whose body starts at `from`,
/// allowing `nesting` levels of inner `/* */`; the input length if unterminated.
fn skip_block_comment(bytes: &[u8], from: usize, nesting: u32) -> usize {
    let mut i = from;
    let mut inner = 0;
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'/', b'*') if inner < nesting => {
                inner += 1;
                i += 2;
            }
            (b'*', b'/') if inner > 0 => {
                inner -= 1;
                i += 2;
            }
            (b'*', b'/') => return i + 2,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Tokenize `sql` using the PostgreSQL dialect.
#[cfg(test)]
pub(crate) fn tokenize(sql: &str) -> Vec<Token> {
    tokenize_with(sql, SqlDialect::Postgres)
}

/// Tokenize `sql` for `dialect`, running every executable comment. Never fails:
/// unterminated constructs span to the end.
pub(crate) fn tokenize_with(sql: &str, dialect: SqlDialect) -> Vec<Token> {
    lex_with(sql, dialect, Reading::RunAll).tokens
}

/// Like [`tokenize_with`] for a specific `reading` (which only matters for
/// MySQL), also reporting the running comments.
pub(crate) fn lex_with(sql: &str, dialect: SqlDialect, reading: Reading) -> Lexed {
    let bytes = sql.as_bytes();
    let limit = bytes.len();
    let mut tokens = Vec::new();
    let mut comments: Vec<RunningComment> = Vec::new();
    // Index into `comments` of the open executable comment.
    let mut in_comment: Option<usize> = None;
    let mut depth = 0u32;
    let mut i = 0;

    while i < limit {
        let b = bytes[i];

        // Whitespace (ASCII). Non-ASCII whitespace is lexed as part of a word,
        // which is harmless for keyword detection.
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // End of the open executable comment.
        if b == b'*'
            && i + 1 < limit
            && bytes[i + 1] == b'/'
            && let Some(open) = in_comment.take()
        {
            let comment = &mut comments[open];
            comment.bytes.end = i + 2;
            comment.tokens.end = tokens.len();
            comment.closed = true;
            i += 2;
            continue;
        }

        // MySQL `#` line comment.
        if dialect == SqlDialect::MySql && b == b'#' {
            i += 1;
            while i < limit && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Line comment: -- ... \n. MySQL needs whitespace, a control character or
        // the end of input after the dashes; `1--1` is arithmetic there.
        if b == b'-'
            && i + 1 < limit
            && bytes[i + 1] == b'-'
            && (dialect != SqlDialect::MySql
                || bytes
                    .get(i + 2)
                    .is_none_or(|c| *c == b' ' || c.is_ascii_control()))
        {
            i += 2;
            while i < limit && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: /* ... */
        if b == b'/' && i + 1 < limit && bytes[i + 1] == b'*' {
            if dialect == SqlDialect::MySql {
                i = match mysql_comment(bytes, i, reading) {
                    MySqlComment::Plain => skip_block_comment(bytes, i + 2, 0),
                    MySqlComment::Skipped(body) => skip_block_comment(bytes, body, 1),
                    MySqlComment::Runs(body) => {
                        // A marker inside a running comment adds no level.
                        if in_comment.is_none() {
                            in_comment = Some(comments.len());
                            comments.push(RunningComment {
                                bytes: i..limit,
                                tokens: tokens.len()..tokens.len(),
                                closed: false,
                            });
                        }
                        body
                    }
                };
                continue;
            }
            // PostgreSQL block comments nest.
            let mut nest: u32 = 1;
            i += 2;
            while i < limit && nest > 0 {
                let c = bytes[i];
                if c == b'/' && i + 1 < limit && bytes[i + 1] == b'*' {
                    nest += 1;
                    i += 2;
                } else if c == b'*' && i + 1 < limit && bytes[i + 1] == b'/' {
                    nest -= 1;
                    i += 2;
                } else {
                    i = (i + utf8_char_len(c)).min(limit);
                }
            }
            continue;
        }

        // Single-quoted string literal. MySQL enables backslash escapes.
        if b == b'\'' {
            let end_pos = scan_quoted_end(bytes, i, limit, b'\'', dialect == SqlDialect::MySql);
            tokens.push(Token {
                kind: TokenKind::Literal,
                text: String::new(),
                start: i,
                end: end_pos,
                depth,
            });
            i = end_pos;
            continue;
        }

        // E'...' escape string literal (PostgreSQL only).
        if dialect == SqlDialect::Postgres
            && (b == b'e' || b == b'E')
            && i + 1 < limit
            && bytes[i + 1] == b'\''
        {
            let end_pos = scan_quoted_end(bytes, i + 1, limit, b'\'', true);
            tokens.push(Token {
                kind: TokenKind::Literal,
                text: String::new(),
                start: i,
                end: end_pos,
                depth,
            });
            i = end_pos;
            continue;
        }

        // Double-quoted identifier (PostgreSQL) or string literal (MySQL).
        if b == b'"' {
            if dialect == SqlDialect::MySql {
                let end_pos = scan_quoted_end(bytes, i, limit, b'"', true);
                tokens.push(Token {
                    kind: TokenKind::Literal,
                    text: String::new(),
                    start: i,
                    end: end_pos,
                    depth,
                });
                i = end_pos;
            } else {
                let start_pos = i;
                let (end_pos, text) = scan_quoted_ident(sql, bytes, i, limit, b'"', false);
                tokens.push(Token {
                    kind: TokenKind::QuotedIdent,
                    text,
                    start: start_pos,
                    end: end_pos,
                    depth,
                });
                i = end_pos;
            }
            continue;
        }

        // Backtick-quoted identifier (MySQL only).
        if dialect == SqlDialect::MySql && b == b'`' {
            let start_pos = i;
            let (end_pos, text) = scan_quoted_ident(sql, bytes, i, limit, b'`', false);
            tokens.push(Token {
                kind: TokenKind::QuotedIdent,
                text,
                start: start_pos,
                end: end_pos,
                depth,
            });
            i = end_pos;
            continue;
        }

        // Dollar-quoted string or positional parameter (PostgreSQL only).
        if dialect == SqlDialect::Postgres && b == b'$' {
            if let Some(open_end) = dollar_quote_open_end(bytes, i) {
                let opening = &sql[i..open_end];
                let end_pos = match sql.get(open_end..).and_then(|rest| rest.find(opening)) {
                    Some(rel) => open_end + rel + opening.len(),
                    None => sql.len(),
                };
                tokens.push(Token {
                    kind: TokenKind::Literal,
                    text: String::new(),
                    start: i,
                    end: end_pos,
                    depth,
                });
                i = end_pos;
                continue;
            }
            if i + 1 < limit && bytes[i + 1].is_ascii_digit() {
                let start_pos = i;
                i += 1;
                while i < limit && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                tokens.push(Token {
                    kind: TokenKind::Literal,
                    text: String::new(),
                    start: start_pos,
                    end: i,
                    depth,
                });
                continue;
            }
            tokens.push(Token {
                kind: TokenKind::Punct('$'),
                text: String::new(),
                start: i,
                end: i + 1,
                depth,
            });
            i += 1;
            continue;
        }

        // Parentheses adjust and record the nesting depth.
        if b == b'(' {
            tokens.push(Token {
                kind: TokenKind::Punct('('),
                text: String::new(),
                start: i,
                end: i + 1,
                depth,
            });
            depth = depth.saturating_add(1);
            i += 1;
            continue;
        }
        if b == b')' {
            depth = depth.saturating_sub(1);
            tokens.push(Token {
                kind: TokenKind::Punct(')'),
                text: String::new(),
                start: i,
                end: i + 1,
                depth,
            });
            i += 1;
            continue;
        }

        // Unquoted word (keyword or identifier).
        if is_word_start(b) {
            let start_pos = i;
            i += 1;
            while i < limit && is_word_cont(bytes[i]) {
                i += 1;
            }
            let text = sql
                .get(start_pos..i)
                .unwrap_or_default()
                .to_ascii_uppercase();
            tokens.push(Token {
                kind: TokenKind::Word,
                text,
                start: start_pos,
                end: i,
                depth,
            });
            continue;
        }

        // Numeric literal (consumed loosely: digits, letters, '.', '_').
        if b.is_ascii_digit() {
            let start_pos = i;
            i += 1;
            while i < limit
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Literal,
                text: String::new(),
                start: start_pos,
                end: i,
                depth,
            });
            continue;
        }

        // Any other ASCII punctuation/operator character. Non-ASCII bytes were
        // already consumed by `is_word_start` above.
        let start_pos = i;
        i = (i + utf8_char_len(b)).min(limit);
        // A server lexes each statement afresh.
        if b == b';'
            && depth == 0
            && reading != Reading::RunAll
            && let Some(open) = in_comment.take()
        {
            comments[open].bytes.end = start_pos;
            comments[open].tokens.end = tokens.len();
        }
        tokens.push(Token {
            kind: TokenKind::Punct(char::from(b)),
            text: String::new(),
            start: start_pos,
            end: i,
            depth,
        });
    }

    if let Some(open) = in_comment {
        comments[open].tokens.end = tokens.len();
    }
    Lexed { tokens, comments }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<TokenKind> {
        tokenize(sql).into_iter().map(|t| t.kind).collect()
    }

    fn words(sql: &str) -> Vec<String> {
        tokenize(sql)
            .into_iter()
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text)
            .collect()
    }

    #[test]
    fn lexes_words_uppercased() {
        assert_eq!(
            words("select Foo, bAr from \"KeepCase\""),
            vec!["SELECT", "FOO", "BAR", "FROM"]
        );
    }

    #[test]
    fn skips_line_comments() {
        let toks = tokenize("select -- comment ; DELETE\n 1");
        assert_eq!(words("select -- comment ; DELETE\n 1"), vec!["SELECT"]);
        assert!(!toks.iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn skips_nested_block_comments() {
        let sql = "select /* outer /* inner ; */ still ; */ 1";
        assert_eq!(words(sql), vec!["SELECT"]);
        assert!(!tokenize(sql).iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn block_comment_ends_at_outermost_close() {
        let sql = "/* a /* b */ c */ select 1";
        assert_eq!(words(sql), vec!["SELECT"]);
    }

    #[test]
    fn single_quoted_strings_hide_keywords_and_punctuation() {
        let sql = "select '; DROP TABLE x', 'it''s'";
        assert_eq!(words(sql), vec!["SELECT"]);
        assert!(!tokenize(sql).iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn regular_strings_do_not_treat_backslash_as_escape() {
        // With standard_conforming_strings, '\' is a complete string.
        let sql = r"select '\'; DROP TABLE x";
        let toks = tokenize(sql);
        assert!(toks.iter().any(|t| t.is_punct(';')));
        assert_eq!(words(sql), vec!["SELECT", "DROP", "TABLE", "X"]);
    }

    #[test]
    fn e_strings_treat_backslash_as_escape() {
        let sql = r"select E'\'; DROP TABLE x; --'";
        assert_eq!(words(sql), vec!["SELECT"]);
        assert!(!tokenize(sql).iter().any(|t| t.is_punct(';')));

        let sql2 = r"select E'\\'; DROP TABLE x";
        let words2: Vec<String> = tokenize(sql2)
            .into_iter()
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text)
            .collect();
        assert_eq!(words2, vec!["SELECT", "DROP", "TABLE", "X"]);
    }

    #[test]
    fn e_string_handles_escaped_quote_then_doubled_quote() {
        let sql = r"select E'\\'''; DELETE FROM t";
        // E'\\''': \\ -> backslash, '' -> quote, then closing '. The DELETE is real.
        let words: Vec<String> = tokenize(sql)
            .into_iter()
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text)
            .collect();
        assert_eq!(words, vec!["SELECT", "DELETE", "FROM", "T"]);
    }

    #[test]
    fn double_quoted_identifiers() {
        let toks = tokenize(r#"select "col;name", "a""b;c" from t"#);
        let idents: Vec<&str> = toks
            .iter()
            .filter(|t| t.kind == TokenKind::QuotedIdent)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(idents, vec!["col;name", "a\"b;c"]);
        assert!(!toks.iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn quoted_keyword_is_not_a_word() {
        let toks = tokenize(r#""DELETE""#);
        assert_eq!(toks.len(), 1);
        assert_eq!(toks[0].kind, TokenKind::QuotedIdent);
        assert_eq!(toks[0].text, "DELETE");
    }

    #[test]
    fn dollar_quoted_strings() {
        let toks = tokenize("SELECT $$; DROP TABLE x; $$");
        assert_eq!(toks.len(), 2);
        assert_eq!(toks[0].text, "SELECT");
        assert_eq!(toks[1].kind, TokenKind::Literal);
        assert!(!toks.iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn tagged_dollar_quoted_strings() {
        let sql = "CREATE FUNCTION f() RETURNS void AS $fn$ BEGIN; DELETE FROM t; END $fn$ LANGUAGE plpgsql";
        let toks = tokenize(sql);
        assert!(!toks.iter().any(|t| t.is_punct(';')));
        let words: Vec<String> = toks
            .iter()
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text.clone())
            .collect();
        assert_eq!(
            words,
            vec![
                "CREATE", "FUNCTION", "F", "RETURNS", "VOID", "AS", "LANGUAGE", "PLPGSQL"
            ]
        );
    }

    #[test]
    fn dollar_quote_tag_must_match_exactly() {
        let sql = "SELECT $a$ inner $ab$ still $a$; SELECT 2";
        let toks = tokenize(sql);
        let semi_count = toks.iter().filter(|t| t.is_punct(';')).count();
        assert_eq!(semi_count, 1);
    }

    #[test]
    fn parameters_are_not_dollar_quotes() {
        let toks = tokenize("SELECT $1, $22; SELECT $3");
        assert_eq!(toks.iter().filter(|t| t.is_punct(';')).count(), 1);
        let literals = toks.iter().filter(|t| t.kind == TokenKind::Literal).count();
        assert_eq!(literals, 3);
    }

    #[test]
    fn dollar_digits_dollar_is_not_a_quote_tag() {
        // `$1$` cannot open a dollar quote: `$1` is a parameter, then `$`.
        let toks = tokenize("SELECT $1$; DROP TABLE x; $1$");
        assert!(toks.iter().any(|t| t.is_punct(';')));
        assert_eq!(toks.iter().filter(|t| t.is_punct(';')).count(), 2);
    }

    #[test]
    fn dollar_quote_supports_unicode_body() {
        let toks = tokenize("SELECT $tag$ äöü; $tag$");
        assert_eq!(toks.len(), 2);
    }

    #[test]
    fn paren_depth_tracking() {
        let toks = tokenize("a (b (c) d) e");
        let depth_of = |text: &str| toks.iter().find(|t| t.text == text).map(|t| t.depth);
        assert_eq!(depth_of("A"), Some(0));
        assert_eq!(depth_of("B"), Some(1));
        assert_eq!(depth_of("C"), Some(2));
        assert_eq!(depth_of("D"), Some(1));
        assert_eq!(depth_of("E"), Some(0));
        // '(' carries outer depth, ')' carries outer depth.
        let parens: Vec<(char, u32)> = toks
            .iter()
            .filter_map(|t| match t.kind {
                TokenKind::Punct(c) if c == '(' || c == ')' => Some((c, t.depth)),
                _ => None,
            })
            .collect();
        assert_eq!(parens, vec![('(', 0), ('(', 1), (')', 1), (')', 0)]);
    }

    #[test]
    fn unterminated_constructs_consume_to_end() {
        let toks = tokenize("SELECT 'abc; DROP TABLE x");
        assert!(!toks.iter().any(|t| t.is_punct(';')));
        let toks = tokenize("SELECT /* abc; DROP TABLE x");
        assert!(!toks.iter().any(|t| t.is_punct(';')));
        let toks = tokenize("SELECT $$ abc; DROP TABLE x");
        assert!(!toks.iter().any(|t| t.is_punct(';')));
        let toks = tokenize("SELECT \"abc; DROP TABLE x");
        assert!(!toks.iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn unterminated_e_string_consumes_to_end() {
        let toks = tokenize(r"SELECT E'abc\'; DROP TABLE x");
        assert!(!toks.iter().any(|t| t.is_punct(';')));
    }

    #[test]
    fn unicode_inside_strings_and_identifiers() {
        let toks = tokenize(r#"SELECT 'äöü😀; x' AS "spä""te" FROM t"#);
        assert!(!toks.iter().any(|t| t.is_punct(';')));
        let ident = toks
            .iter()
            .find(|t| t.kind == TokenKind::QuotedIdent)
            .map(|t| t.text.as_str());
        assert_eq!(ident, Some("spä\"te"));
    }

    #[test]
    fn token_offsets_cover_source() {
        let sql = "  SELECT 1 ";
        let toks = tokenize(sql);
        assert_eq!(&sql[toks[0].start..toks[0].end], "SELECT");
        assert_eq!(&sql[toks[1].start..toks[1].end], "1");
    }

    #[test]
    fn empty_input_has_no_tokens() {
        assert!(tokenize("").is_empty());
        assert!(tokenize("   \n\t").is_empty());
        assert!(kinds("-- only a comment").is_empty());
    }

    #[test]
    fn non_ascii_words_are_lexed_as_single_words() {
        let toks = tokenize("SELECT übung FROM täble");
        let words: Vec<String> = toks
            .iter()
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text.clone())
            .collect();
        assert_eq!(words.len(), 4);
        assert_eq!(words[0], "SELECT");
        assert_eq!(words[2], "FROM");
    }

    // ------------------------------------------------------------------ MySQL

    fn tokenize_mysql(sql: &str) -> Vec<Token> {
        tokenize_with(sql, SqlDialect::MySql)
    }

    fn mysql_words(sql: &str) -> Vec<String> {
        tokenize_mysql(sql)
            .into_iter()
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text)
            .collect()
    }

    fn has_semicolon(tokens: &[Token]) -> bool {
        tokens.iter().any(|t| t.is_punct(';'))
    }

    #[test]
    fn mysql_backtick_identifiers_hide_semicolons_and_double_backticks() {
        let sql = "SELECT `a;b`, `we``ird` FROM `t``x`";
        let toks = tokenize_mysql(sql);
        assert!(!has_semicolon(&toks));
        let idents: Vec<&str> = toks
            .iter()
            .filter(|t| t.kind == TokenKind::QuotedIdent)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(idents, vec!["a;b", "we`ird", "t`x"]);
        assert_eq!(mysql_words(sql), vec!["SELECT", "FROM"]);
    }

    #[test]
    fn mysql_hash_and_dash_comments() {
        let sql = "SELECT 1 # ; DROP TABLE x\nFROM t";
        assert_eq!(mysql_words(sql), vec!["SELECT", "FROM", "T"]);
        assert!(!has_semicolon(&tokenize_mysql(sql)));

        let sql = "SELECT 1 -- ; DROP TABLE x\nFROM t";
        assert_eq!(mysql_words(sql), vec!["SELECT", "FROM", "T"]);
        assert!(!has_semicolon(&tokenize_mysql(sql)));

        // A trailing `#` comment with no newline consumes to the end.
        let toks = tokenize_mysql("SELECT 1 # ; DROP TABLE x");
        assert_eq!(mysql_words("SELECT 1 # ; DROP TABLE x"), vec!["SELECT"]);
        assert!(!has_semicolon(&toks));
    }

    #[test]
    fn mysql_block_comments_do_not_nest() {
        let sql = "SELECT 1 /* a /* b */ ; DROP TABLE x */";
        let toks = tokenize_mysql(sql);
        assert!(has_semicolon(&toks));
        let words = mysql_words(sql);
        assert!(words.contains(&"DROP".to_string()));

        // A closed comment must not swallow a single trailing byte.
        let toks = tokenize_mysql("SELECT 1 /* c */;");
        assert!(has_semicolon(&toks));
        assert_eq!(
            mysql_words("SELECT 1 /* c */ FROM t"),
            vec!["SELECT", "FROM", "T"]
        );
    }

    #[test]
    fn mysql_executable_comments_are_lexed_as_code() {
        let sql = "SELECT 1 /*! ; DROP TABLE x */";
        let toks = tokenize_mysql(sql);
        assert!(has_semicolon(&toks));
        assert_eq!(mysql_words(sql), vec!["SELECT", "DROP", "TABLE", "X"]);

        let sql = "SELECT /*!50000 ; DELETE FROM t */";
        let toks = tokenize_mysql(sql);
        assert!(has_semicolon(&toks));
        assert_eq!(mysql_words(sql), vec!["SELECT", "DELETE", "FROM", "T"]);

        let sql = "SELECT /*!50000 1 */";
        assert_eq!(mysql_words(sql), vec!["SELECT"]);
        assert!(!has_semicolon(&tokenize_mysql(sql)));

        // MariaDB executable comment syntax.
        let sql = "SELECT 1 /*M! ; DROP TABLE x */";
        assert!(has_semicolon(&tokenize_mysql(sql)));
        assert!(mysql_words(sql).contains(&"DROP".to_string()));

        // Backtick identifier inside an executable comment still hides `;`.
        let sql = "SELECT /*!50000 `a;b` */";
        let toks = tokenize_mysql(sql);
        assert!(!has_semicolon(&toks));
        assert_eq!(
            toks.iter()
                .filter(|t| t.kind == TokenKind::QuotedIdent)
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a;b"]
        );

        // Token offsets point into the original SQL, not the comment body.
        let sql = "SELECT 1 /*! ; DROP */";
        let drop = tokenize_mysql(sql)
            .into_iter()
            .find(|t| t.is_word("DROP"))
            .unwrap();
        assert_eq!(&sql[drop.start..drop.end], "DROP");
    }

    #[test]
    fn mysql_double_quoted_strings() {
        let sql = r#"SELECT "a; DROP TABLE x""#;
        assert_eq!(mysql_words(sql), vec!["SELECT"]);
        assert!(!has_semicolon(&tokenize_mysql(sql)));

        // Backslash escapes a double quote inside a double-quoted string.
        let sql = r#"SELECT "a\" ; DROP TABLE x"; SELECT 2"#;
        let toks = tokenize_mysql(sql);
        assert_eq!(toks.iter().filter(|t| t.is_punct(';')).count(), 1);

        // Doubled double quote escapes too.
        let sql = r#"SELECT "a""b;c" FROM t"#;
        assert!(!has_semicolon(&tokenize_mysql(sql)));
        assert_eq!(mysql_words(sql), vec!["SELECT", "FROM", "T"]);
    }

    #[test]
    fn mysql_single_quoted_strings_use_backslash_escapes() {
        // The backslash escapes the quote, so the whole rest is one literal.
        let sql = r"SELECT 'a\';DROP TABLE x;--'";
        assert_eq!(mysql_words(sql), vec!["SELECT"]);
        assert!(!has_semicolon(&tokenize_mysql(sql)));

        // An escaped backslash leaves the closing quote active, so `;` is code.
        let sql = r"SELECT 'a\\'; DROP TABLE x";
        let toks = tokenize_mysql(sql);
        assert!(has_semicolon(&toks));
        assert!(mysql_words(sql).contains(&"DROP".to_string()));

        let sql = "SELECT 'it''s; ok'";
        assert!(!has_semicolon(&tokenize_mysql(sql)));
    }

    #[test]
    fn mysql_has_no_dollar_quoting_and_no_e_prefix() {
        let sql = "SELECT $tag$ ; DROP TABLE x; $tag$";
        let toks = tokenize_mysql(sql);
        assert_eq!(toks.iter().filter(|t| t.is_punct(';')).count(), 2);

        let sql = "SELECT $$; DROP TABLE x";
        assert!(has_semicolon(&tokenize_mysql(sql)));

        let sql = "SELECT E'abc'";
        assert_eq!(mysql_words(sql), vec!["SELECT", "E"]);
    }

    #[test]
    fn mysql_unterminated_constructs_consume_to_the_end() {
        assert!(!has_semicolon(&tokenize_mysql("SELECT `abc; DROP TABLE x")));
        assert!(!has_semicolon(&tokenize_mysql(
            "SELECT \"abc; DROP TABLE x"
        )));
        assert!(!has_semicolon(&tokenize_mysql("SELECT 'abc; DROP TABLE x")));
        assert!(!has_semicolon(&tokenize_mysql(
            "SELECT /* abc; DROP TABLE x"
        )));
        // Unterminated executable comment still exposes its content as code.
        assert!(has_semicolon(&tokenize_mysql(
            "SELECT /*!50000 ; DROP TABLE x"
        )));
    }

    fn server(sql: &str, flavour: Flavour, version: u32) -> Vec<String> {
        lex_with(sql, SqlDialect::MySql, Reading::Server { flavour, version })
            .tokens
            .into_iter()
            .map(|t| sql[t.start..t.end].to_string())
            .collect()
    }

    use Flavour::{MariaDb, MySqlFiveDigit, MySqlSixDigit};

    #[test]
    fn mysql_short_version_digits_are_code_for_servers() {
        let sql = "/*!1234 x */";
        for flavour in [MySqlSixDigit, MySqlFiveDigit, MariaDb] {
            assert_eq!(server(sql, flavour, 0), ["1234", "x"]);
        }
        assert_eq!(mysql_words(sql), ["X"]);
        assert_eq!(tokenize_mysql(sql).len(), 1);
    }

    #[test]
    fn mysql_version_has_five_or_six_digits() {
        let sql = "/*!800301 x */";
        assert_eq!(server(sql, MySqlSixDigit, 800301), ["x"]);
        assert!(server(sql, MySqlSixDigit, 800300).is_empty());
        assert_eq!(server(sql, MySqlFiveDigit, 80030), ["1", "x"]);
        assert!(server(sql, MySqlFiveDigit, 80029).is_empty());
    }

    #[test]
    fn mysql_mariadb_range_and_marker_variants() {
        let bang = "/*!50700 x */";
        assert!(server(bang, MariaDb, 110000).is_empty());
        assert_eq!(server(bang, MySqlSixDigit, 80000), ["x"]);
        assert_eq!(server("/*!100100 x */", MariaDb, 110000), ["x"]);
        let upper = "/*M!50700 x */";
        assert_eq!(server(upper, MariaDb, 110000), ["x"]);
        assert!(server(upper, MySqlSixDigit, 999999).is_empty());
        assert!(server(upper, MySqlFiveDigit, 99999).is_empty());
        for flavour in [MySqlSixDigit, MySqlFiveDigit, MariaDb] {
            assert!(server("/*m! x */", flavour, 999999).is_empty());
        }
        assert_eq!(mysql_words("/*m! x */"), ["X"]);
    }

    #[test]
    fn mysql_skipped_comments_allow_one_nested_level() {
        let sql = "/*!99999 a /* b */ c */ d";
        assert_eq!(server(sql, MySqlSixDigit, 0), ["d"]);
        let sql = "/*!99999 /* /* */ c */ d";
        assert_eq!(server(sql, MySqlSixDigit, 0), ["d"]);
        // Plain comments do not nest.
        let sql = "/*M! /* */ d";
        assert_eq!(server(sql, MySqlSixDigit, 0), ["d"]);
    }

    #[test]
    fn mysql_semicolon_ends_the_comment_for_servers_only() {
        let sql = "/*!50000 a; b */";
        let reading = Reading::Server {
            flavour: MySqlSixDigit,
            version: 80000,
        };
        let lexed = lex_with(sql, SqlDialect::MySql, reading);
        assert!(!lexed.comments[0].closed);
        assert_eq!(server(sql, MySqlSixDigit, 80000), ["a", ";", "b", "*", "/"]);
        let lexed = lex_with(sql, SqlDialect::MySql, Reading::RunAll);
        assert!(lexed.comments[0].closed);
        assert_eq!(lexed.tokens.len(), 3);
    }

    #[test]
    fn mysql_string_in_running_comment_hides_the_close() {
        let sql = "/*! + '*/' ; x -- */'\n y */";
        let lexed = lex_with(sql, SqlDialect::MySql, Reading::RunAll);
        assert_eq!(mysql_words(sql), ["X", "Y"]);
        assert_eq!(
            lexed.comments,
            [RunningComment {
                bytes: 0..sql.len(),
                tokens: 0..lexed.tokens.len(),
                closed: true,
            }]
        );
    }

    #[test]
    fn mysql_readings_are_capped_at_32_versions() {
        let script = |n: u32| {
            (0..n)
                .map(|v| format!("/*!{} x */", 10000 + v))
                .collect::<String>()
        };
        assert_eq!(mysql_readings(&script(32)).unwrap().len(), 1 + 3 * 33);
        assert_eq!(mysql_readings(&script(33)), None);
        assert_eq!(mysql_readings("SELECT 1"), Some(vec![Reading::RunAll]));
        // A sixth digit yields both prefixes.
        assert_eq!(mysql_readings("/*!800301 */").unwrap().len(), 1 + 3 * 3);
    }

    #[test]
    fn mysql_unterminated_and_multibyte_comments_do_not_panic() {
        for sql in [
            "/*",
            "/*!",
            "/*M!",
            "/*!99999",
            "/*!99999 /* a",
            "/*!99999 ä😀 */ /*! ö */ /* ü",
            "/*!1ä /*M!😀",
        ] {
            for reading in mysql_readings(sql).unwrap() {
                lex_with(sql, SqlDialect::MySql, reading);
            }
        }
    }
}
