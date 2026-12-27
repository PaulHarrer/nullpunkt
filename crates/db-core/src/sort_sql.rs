//! Analyses and rewrites the `ORDER BY` of one read statement, so that result
//! headers can show and toggle the sort of the SQL in the editor.
//!
//! This is not a SQL parser: it only looks at the tokens of the statement's own
//! parenthesis depth, so subqueries, windows and aggregates are never touched.
//! Whenever the structure is unclear, sorting is reported as unavailable or a
//! term as unmapped, and every edit is re-checked before it is returned.

use std::ops::Range;

use crate::dialect::SqlDialect;
use crate::model::SortDirection;
use crate::sql_guard::lexer::{Token, TokenKind, tokenize_with};
use crate::sql_guard::{StatementKind, classify_with, parse_with, split_statements_with};

/// One `ORDER BY` term, in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortTermInfo {
    /// Result column index; `None` is an expression that cannot be mapped.
    pub column: Option<usize>,
    pub direction: SortDirection,
}

/// Replacement of `range` (bytes, relative to the analysed SQL) by `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlEdit {
    pub range: Range<usize>,
    pub text: String,
}

/// The sort of `sql`, whose result has `columns`.
///
/// `None` means sorting is unavailable; an empty list means the statement is
/// sortable but has no `ORDER BY`. Later repetitions of a column are omitted.
pub fn statement_sort(
    sql: &str,
    columns: &[String],
    dialect: SqlDialect,
) -> Option<Vec<SortTermInfo>> {
    let analysis = Analysis::new(sql, columns, dialect)?;
    let mut out: Vec<SortTermInfo> = Vec::new();
    for term in &analysis.terms {
        if term.column.is_none() || !out.iter().any(|seen| seen.column == term.column) {
            out.push(SortTermInfo {
                column: term.column,
                direction: term.direction,
            });
        }
    }
    Some(out)
}

/// Cycle the sort of result column `column`: unsorted, ascending, descending,
/// unsorted.
///
/// `unique_key` holds the result columns forming the complete primary key of the
/// only source table, else it is empty. A new sort goes before trailing terms
/// that are exactly this key, because it would have no visible effect after them.
pub fn toggle_statement_sort(
    sql: &str,
    columns: &[String],
    column: usize,
    unique_key: &[usize],
    dialect: SqlDialect,
) -> Option<SqlEdit> {
    if column >= columns.len() {
        return None;
    }
    let analysis = Analysis::new(sql, columns, dialect)?;
    let (edit, expected) = match analysis.direction_of(column) {
        Some(SortDirection::Asc) => (analysis.descend(column)?, Some(SortDirection::Desc)),
        Some(SortDirection::Desc) => (analysis.remove(column)?, None),
        None => (analysis.add(column, unique_key)?, Some(SortDirection::Asc)),
    };

    let mut new_sql = sql.to_string();
    new_sql.replace_range(edit.range.clone(), &edit.text);
    let checked = Analysis::new(&new_sql, columns, dialect)?;
    let unchanged = analysis.outside_order_by() == checked.outside_order_by();
    (unchanged && checked.direction_of(column) == expected).then_some(edit)
}

/// One comma separated `ORDER BY` entry, as token indices.
struct RawTerm {
    /// The whole entry.
    tokens: Range<usize>,
    /// Without direction and `NULLS` clause.
    body: Range<usize>,
    /// The `ASC`/`DESC` word, if written.
    direction_token: Option<usize>,
}

/// A sort key; MySQL's `(x IS NULL), x` is a single one.
struct Term {
    raw: Range<usize>,
    column: Option<usize>,
    direction: SortDirection,
}

struct OrderBy {
    /// Index of the `ORDER` word.
    start: usize,
    /// One past the last token of the clause.
    end: usize,
}

/// The only source of a `FROM` clause with one plain, optionally aliased name.
struct Relation {
    name: Vec<String>,
    /// Comparison key and source text.
    alias: Option<(String, String)>,
}

enum Item {
    /// `*` (`bare`) or `name.*`.
    Star { bare: bool },
    /// `[q.]col [[AS] alias]`; `reference` covers `[q.]col`.
    Column {
        parts: Vec<String>,
        reference: Range<usize>,
    },
    /// Anything computed.
    Other { tokens: Range<usize> },
}

struct Analysis<'a> {
    sql: &'a str,
    dialect: SqlDialect,
    /// All tokens, including a terminating `;`.
    tokens: Vec<Token>,
    /// Comparison keys of the result column names.
    keys: Vec<String>,
    columns: &'a [String],
    /// Token range of the statement.
    statement: Range<usize>,
    set_operation: bool,
    relation: Option<Relation>,
    items: Vec<Item>,
    /// Select item producing each result column, where it is known.
    item_of: Vec<Option<usize>>,
    /// Result columns produced by a `*`.
    star_covered: Vec<bool>,
    order_by: Option<OrderBy>,
    /// Index of the token after which a new `ORDER BY` goes.
    body_last: usize,
    raw: Vec<RawTerm>,
    terms: Vec<Term>,
}

impl<'a> Analysis<'a> {
    fn new(sql: &'a str, columns: &'a [String], dialect: SqlDialect) -> Option<Self> {
        let mysql = dialect == SqlDialect::MySql;
        if columns.is_empty() || (mysql && ["/*!", "/*M!", "/*m!"].iter().any(|m| sql.contains(m)))
        {
            return None;
        }
        let spans = split_statements_with(sql, dialect);
        let [span] = spans.as_slice() else {
            return None;
        };
        if classify_with(span.as_str(sql), dialect) != StatementKind::Read {
            return None;
        }
        let tokens = tokenize_with(sql, dialect);
        let lo = tokens.iter().position(|t| t.start == span.start)?;
        let hi = tokens.iter().rposition(|t| t.end == span.end)? + 1;
        let statement = lo..hi;

        let main = if tokens[lo].is_word("WITH") {
            parse_with(&tokens[..hi], lo, hi, 0)?.main_lo
        } else {
            lo
        };

        let mut analysis = Analysis {
            sql,
            dialect,
            keys: Vec::new(),
            columns,
            statement,
            set_operation: false,
            relation: None,
            items: Vec::new(),
            item_of: vec![None; columns.len()],
            star_covered: vec![false; columns.len()],
            order_by: None,
            body_last: hi - 1,
            raw: Vec::new(),
            terms: Vec::new(),
            tokens,
        };
        analysis.keys = columns.iter().map(|c| analysis.key(c)).collect();
        if !analysis.keyword(main, "SELECT") {
            return None;
        }
        analysis.scan_clauses(main)?;
        analysis.scan_select(main);
        analysis.scan_terms()?;
        Some(analysis)
    }

    // -- token helpers ------------------------------------------------------

    /// `word` as a keyword at the statement's depth. Names following `.`, `@`
    /// or `AS` are never keywords.
    fn keyword(&self, idx: usize, word: &str) -> bool {
        let Some(token) = self.tokens.get(idx) else {
            return false;
        };
        if token.depth != 0 || !token.is_word(word) {
            return false;
        }
        match idx.checked_sub(1).map(|i| &self.tokens[i]) {
            Some(prev) => !(prev.is_punct('.') || prev.is_punct('@') || prev.is_word("AS")),
            None => true,
        }
    }

    fn any_keyword(&self, idx: usize, words: &[&str]) -> bool {
        words.iter().any(|word| self.keyword(idx, word))
    }

    fn punct(&self, idx: usize, ch: char) -> bool {
        self.tokens.get(idx).is_some_and(|t| t.is_punct(ch))
    }

    fn source(&self, idx: usize) -> &'a str {
        let sql: &'a str = self.sql;
        self.tokens
            .get(idx)
            .and_then(|t| sql.get(t.start..t.end))
            .unwrap_or_default()
    }

    /// Comparison key of an identifier's exact name.
    fn key(&self, name: &str) -> String {
        match self.dialect {
            SqlDialect::Postgres => name.to_string(),
            SqlDialect::MySql => name.to_lowercase(),
        }
    }

    /// Comparison key of an identifier token.
    fn identifier(&self, idx: usize) -> Option<String> {
        let token = self.tokens.get(idx)?;
        match token.kind {
            // PostgreSQL folds unquoted names to lower case.
            TokenKind::Word => Some(match self.dialect {
                SqlDialect::Postgres => self.source(idx).to_ascii_lowercase(),
                SqlDialect::MySql => self.key(self.source(idx)),
            }),
            TokenKind::QuotedIdent => Some(self.key(&token.text)),
            _ => None,
        }
    }

    /// `ident(.ident)*` starting at `range.start`: the parts and the end index.
    fn name_at(&self, range: Range<usize>) -> Option<(Vec<String>, usize)> {
        let mut parts = vec![self.identifier(range.start)?];
        let mut i = range.start + 1;
        while i + 1 < range.end && self.punct(i, '.') {
            parts.push(self.identifier(i + 1)?);
            i += 2;
        }
        Some((parts, i))
    }

    /// Split at commas outside parentheses and brackets.
    fn split_list(&self, range: Range<usize>) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let mut start = range.start;
        let mut brackets = 0u32;
        for i in range.clone() {
            let token = &self.tokens[i];
            if token.is_punct('[') {
                brackets += 1;
            } else if token.is_punct(']') {
                brackets = brackets.saturating_sub(1);
            } else if token.depth == 0 && brackets == 0 && token.is_punct(',') {
                out.push(start..i);
                start = i + 1;
            }
        }
        out.push(start..range.end);
        out
    }

    // -- analysis -----------------------------------------------------------

    /// Find `ORDER BY`, the row limit and set operations, and reject clauses
    /// that make rewriting unsafe.
    fn scan_clauses(&mut self, main: usize) -> Option<()> {
        let mysql = self.dialect == SqlDialect::MySql;
        let end = self.statement.end;
        let mut order = None;
        let mut limit = None;
        let mut has_limit = false;
        for i in main..end {
            if self.any_keyword(i, &["FOR", "LOCK"])
                || (mysql && self.keyword(i, "PROCEDURE"))
                || (self.keyword(i, "DISTINCT") && self.keyword(i + 1, "ON"))
            {
                return None;
            }
            if self.keyword(i, "ORDER") && self.keyword(i + 1, "BY") {
                if order.is_some() || limit.is_some() {
                    return None;
                }
                order = Some(i);
            }
            let row_limit = self.keyword(i, "LIMIT");
            let offset = self.any_keyword(i, &["OFFSET", "FETCH"]);
            if mysql && offset && !has_limit {
                return None;
            }
            has_limit |= row_limit;
            if (row_limit || (!mysql && offset)) && limit.is_none() {
                limit = Some(i);
            }
            if self.any_keyword(i, &["UNION", "INTERSECT", "EXCEPT"]) {
                if order.is_some() || limit.is_some() {
                    return None;
                }
                self.set_operation = true;
            }
        }
        let body_end = limit.unwrap_or(end);
        self.body_last = body_end.checked_sub(1)?;
        self.order_by = order.map(|start| OrderBy {
            start,
            end: body_end,
        });
        Some(())
    }

    /// Read the first select list and its `FROM` clause.
    fn scan_select(&mut self, main: usize) {
        const MODIFIERS: &[&str] = &[
            "ALL",
            "DISTINCT",
            "DISTINCTROW",
            "HIGH_PRIORITY",
            "STRAIGHT_JOIN",
            "SQL_SMALL_RESULT",
            "SQL_BIG_RESULT",
            "SQL_BUFFER_RESULT",
            "SQL_CACHE",
            "SQL_NO_CACHE",
            "SQL_CALC_FOUND_ROWS",
        ];
        const CLAUSES: &[&str] = &[
            "WHERE",
            "GROUP",
            "HAVING",
            "WINDOW",
            "ORDER",
            "LIMIT",
            "OFFSET",
            "FETCH",
            "UNION",
            "INTERSECT",
            "EXCEPT",
        ];
        let end = self.statement.end;
        let mut start = main + 1;
        while self.any_keyword(start, MODIFIERS) {
            start += 1;
        }
        let list_end = (start..end)
            .find(|&i| {
                self.any_keyword(i, CLAUSES)
                    // Not the operator `IS [NOT] DISTINCT FROM`.
                    || (self.keyword(i, "FROM") && !(i > start && self.keyword(i - 1, "DISTINCT")))
            })
            .unwrap_or(end);

        if self.keyword(list_end, "FROM") {
            let from = list_end + 1;
            let from_end = (from..end)
                .find(|&i| self.any_keyword(i, CLAUSES))
                .unwrap_or(end);
            self.relation = self.relation_in(from..from_end);
        }

        self.items = self
            .split_list(start..list_end)
            .into_iter()
            .map(|range| self.item(range))
            .collect();
        self.assign_columns();
    }

    fn relation_in(&self, mut range: Range<usize>) -> Option<Relation> {
        if self.dialect == SqlDialect::Postgres && self.keyword(range.start, "ONLY") {
            range.start += 1;
        }
        if range.is_empty() {
            return None;
        }
        let (name, mut i) = self.name_at(range.clone())?;
        if self.keyword(i, "AS") {
            i += 1;
        }
        let alias = if i < range.end {
            let alias = (self.identifier(i)?, self.source(i).to_string());
            i += 1;
            Some(alias)
        } else {
            None
        };
        (i == range.end).then_some(Relation { name, alias })
    }

    fn item(&self, range: Range<usize>) -> Item {
        let other = Item::Other {
            tokens: range.clone(),
        };
        if range.is_empty() {
            return other;
        }
        if self.punct(range.end - 1, '*') {
            if range.len() == 1 {
                return Item::Star { bare: true };
            }
            return match self.name_at(range.start..range.end - 1) {
                Some((_, i)) if i + 2 == range.end && self.punct(i, '.') => {
                    Item::Star { bare: false }
                }
                _ => other,
            };
        }
        // Words that start an expression rather than a column reference.
        if ["NOT", "NULL", "TRUE", "FALSE", "BINARY"]
            .iter()
            .any(|word| self.keyword(range.start, word))
        {
            return other;
        }
        let Some((parts, after)) = self.name_at(range.clone()) else {
            return other;
        };
        let rest = range.end - after;
        let aliased = match rest {
            0 => true,
            1 => {
                self.identifier(after).is_some() && !self.any_keyword(after, &["ISNULL", "NOTNULL"])
            }
            2 => self.keyword(after, "AS"),
            _ => false,
        };
        if aliased {
            Item::Column {
                parts,
                reference: range.start..after,
            }
        } else {
            other
        }
    }

    /// Match select items to result columns, counting from both ends around `*`.
    fn assign_columns(&mut self) {
        let count = self.columns.len();
        let is_star = |item: &Item| matches!(item, Item::Star { .. });
        let Some(first) = self.items.iter().position(is_star) else {
            if self.items.len() == count {
                self.item_of = (0..count).map(Some).collect();
            }
            return;
        };
        let last = self.items.iter().rposition(is_star).unwrap_or(first);
        let trailing = self.items.len() - last - 1;
        if first + trailing > count {
            return;
        }
        for column in 0..first {
            self.item_of[column] = Some(column);
        }
        for offset in 0..trailing {
            self.item_of[count - trailing + offset] = Some(last + 1 + offset);
        }
        if self.items[first..=last].iter().all(is_star) {
            for column in first..count - trailing {
                self.item_of[column] = Some(first);
                self.star_covered[column] = true;
            }
        }
    }

    fn scan_terms(&mut self) -> Option<()> {
        let Some(order) = &self.order_by else {
            return Some(());
        };
        let mut raw = Vec::new();
        for tokens in self.split_list(order.start + 2..order.end) {
            if tokens.is_empty() {
                return None;
            }
            let mut body = tokens.clone();
            if body.len() >= 3
                && self.keyword(body.end - 2, "NULLS")
                && self.any_keyword(body.end - 1, &["FIRST", "LAST"])
            {
                body.end -= 2;
            }
            let mut direction_token = None;
            if body.len() >= 2 && self.any_keyword(body.end - 1, &["ASC", "DESC"]) {
                body.end -= 1;
                direction_token = Some(body.end);
            }
            raw.push(RawTerm {
                tokens,
                body,
                direction_token,
            });
        }

        let mut terms = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            let paired = self.dialect == SqlDialect::MySql
                && raw
                    .get(i + 1)
                    .is_some_and(|next| self.is_null_flag(&raw[i].body, &next.body));
            let main = i + usize::from(paired);
            let term = &raw[main];
            let direction = match term.direction_token {
                Some(token) if self.keyword(token, "DESC") => SortDirection::Desc,
                _ => SortDirection::Asc,
            };
            terms.push(Term {
                raw: i..main + 1,
                column: self.column_of(term.body.clone()),
                direction,
            });
            i = main + 1;
        }
        self.raw = raw;
        self.terms = terms;
        Some(())
    }

    /// Whether `flag` is `(x IS NULL)` for the expression `x` in `body`.
    fn is_null_flag(&self, flag: &Range<usize>, body: &Range<usize>) -> bool {
        let mut inner = flag.clone();
        if inner.len() > 2 && self.punct(inner.start, '(') && self.punct(inner.end - 1, ')') {
            inner = inner.start + 1..inner.end - 1;
        }
        inner.len() == body.len() + 2
            && self.tokens[inner.end - 2].is_word("IS")
            && self.tokens[inner.end - 1].is_word("NULL")
            && inner.zip(body.clone()).all(|(a, b)| {
                match (self.identifier(a), self.identifier(b)) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => self.source(a) == self.source(b),
                    _ => false,
                }
            })
    }

    /// The only result column with this comparison key.
    fn unique_column(&self, key: &str) -> Option<usize> {
        let mut found = self.keys.iter().enumerate().filter(|(_, k)| *k == key);
        let (column, _) = found.next()?;
        found.next().is_none().then_some(column)
    }

    /// Whether `qualifier` names the single source relation.
    fn names_relation(&self, qualifier: &[String]) -> bool {
        self.relation.as_ref().is_some_and(|relation| {
            relation
                .alias
                .as_ref()
                .is_some_and(|(key, _)| qualifier == std::slice::from_ref(key))
                || qualifier == relation.name.as_slice()
                || qualifier == &relation.name[relation.name.len() - 1..]
        })
    }

    /// Drop a qualifier that only names the single source relation.
    fn unqualified<'p>(&self, parts: &'p [String]) -> &'p [String] {
        match parts.split_last() {
            Some((_, qualifier)) if self.names_relation(qualifier) => &parts[qualifier.len()..],
            _ => parts,
        }
    }

    /// The result column an `ORDER BY` expression sorts by.
    fn column_of(&self, body: Range<usize>) -> Option<usize> {
        if body.len() == 1 && self.tokens[body.start].kind == TokenKind::Literal {
            let number: usize = self.source(body.start).parse().ok()?;
            return (1..=self.columns.len())
                .contains(&number)
                .then(|| number - 1);
        }
        if body.is_empty() {
            return None;
        }
        let (parts, end) = self.name_at(body.clone())?;
        if end != body.end {
            return None;
        }
        if let [name] = parts.as_slice()
            && let Some(column) = self.unique_column(name)
        {
            return Some(column);
        }
        // In a set operation the select items are not in scope.
        if self.set_operation {
            return None;
        }
        let wanted = self.unqualified(&parts);
        let item = (0..self.columns.len()).find(|&column| {
            matches!(
                self.item_of[column].map(|i| &self.items[i]),
                Some(Item::Column { parts, .. }) if self.unqualified(parts) == wanted
            )
        });
        if item.is_some() {
            return item;
        }
        let (name, qualifier) = parts.split_last()?;
        if !self.names_relation(qualifier) {
            return None;
        }
        self.unique_column(name)
            .filter(|&column| self.star_covered[column])
    }

    fn direction_of(&self, column: usize) -> Option<SortDirection> {
        self.terms
            .iter()
            .find(|term| term.column == Some(column))
            .map(|term| term.direction)
    }

    // -- rewriting ----------------------------------------------------------

    /// Kind and text of every token that is not part of the `ORDER BY`.
    fn outside_order_by(&self) -> Vec<(TokenKind, &str)> {
        let clause = self
            .order_by
            .as_ref()
            .map_or(0..0, |order| order.start..order.end);
        (0..self.tokens.len())
            .filter(|i| !clause.contains(i))
            .map(|i| (self.tokens[i].kind, self.source(i)))
            .collect()
    }

    fn start_of(&self, term: usize) -> usize {
        self.tokens[self.raw[term].tokens.start].start
    }

    fn end_of(&self, term: usize) -> usize {
        self.tokens[self.raw[term].tokens.end - 1].end
    }

    fn descend(&self, column: usize) -> Option<SqlEdit> {
        let term = self.terms.iter().find(|t| t.column == Some(column))?;
        let raw = &self.raw[term.raw.end - 1];
        Some(match raw.direction_token {
            Some(i) => SqlEdit {
                range: self.tokens[i].start..self.tokens[i].end,
                text: "DESC".into(),
            },
            None => {
                let at = self.tokens[raw.body.end - 1].end;
                SqlEdit {
                    range: at..at,
                    text: " DESC".into(),
                }
            }
        })
    }

    /// Remove every term of `column`.
    fn remove(&self, column: usize) -> Option<SqlEdit> {
        let order = self.order_by.as_ref()?;
        let mut removed = vec![false; self.raw.len()];
        for term in self.terms.iter().filter(|t| t.column == Some(column)) {
            removed[term.raw.clone()].fill(true);
        }

        if removed.iter().all(|&r| r) {
            let mut start = self.tokens[order.start].start;
            let previous_end = self.tokens[order.start.checked_sub(1)?].end;
            if self.sql[previous_end..start].trim().is_empty() {
                start = previous_end;
            }
            return Some(SqlEdit {
                range: start..self.end_of(self.raw.len() - 1),
                text: String::new(),
            });
        }

        // One deletion, with its comma, per run of removed entries.
        let mut cuts: Vec<Range<usize>> = Vec::new();
        let mut i = 0;
        while i < removed.len() {
            if !removed[i] {
                i += 1;
                continue;
            }
            let mut next = i;
            while removed.get(next) == Some(&true) {
                next += 1;
            }
            cuts.push(if i > 0 {
                self.end_of(i - 1)..self.end_of(next - 1)
            } else {
                self.start_of(0)..self.start_of(next)
            });
            i = next;
        }
        let range = cuts.first()?.start..cuts.last()?.end;
        let mut text = String::new();
        let mut kept_from = range.start;
        for cut in cuts {
            text.push_str(&self.sql[kept_from..cut.start]);
            kept_from = cut.end;
        }
        Some(SqlEdit { range, text })
    }

    /// The `ORDER BY` entry for a new ascending sort by `column`.
    fn new_term(&self, column: usize) -> Option<String> {
        let mysql = self.dialect == SqlDialect::MySql;
        let name = &self.columns[column];
        let unique = !name.is_empty() && self.unique_column(&self.keys[column]) == Some(column);
        let item = self.item_of[column].map(|i| &self.items[i]);
        let computed_without_alias = mysql
            && matches!(item, Some(Item::Other { tokens }) if !self.has_alias(tokens, column));

        // The reference, and whether it may be used inside an expression.
        let (reference, in_expression) = if !unique || computed_without_alias {
            ((column + 1).to_string(), false)
        } else {
            let quoted = self.dialect.quote_ident(name).ok()?;
            match item {
                Some(Item::Star { bare }) if !self.set_operation && self.star_covered[column] => {
                    let alias = self.relation.as_ref().and_then(|r| r.alias.as_ref());
                    let reference = match alias {
                        Some((_, alias)) => format!("{alias}.{quoted}"),
                        None => quoted,
                    };
                    (reference, *bare || self.relation.is_some())
                }
                Some(Item::Column { parts, reference }) if mysql && !self.set_operation => {
                    // A bare source name may be another column's output name.
                    let shadowed = matches!(
                        parts.as_slice(),
                        [part] if self.keys.iter().enumerate()
                            .any(|(i, key)| i != column && key == part)
                    );
                    if shadowed {
                        (quoted, false)
                    } else {
                        let start = self.tokens[reference.start].start;
                        let end = self.tokens[reference.end - 1].end;
                        (self.sql[start..end].to_string(), true)
                    }
                }
                _ => (quoted, false),
            }
        };

        Some(match self.dialect {
            SqlDialect::Postgres => format!("{reference} ASC NULLS LAST"),
            SqlDialect::MySql if in_expression => {
                format!("({reference} IS NULL), {reference} ASC")
            }
            SqlDialect::MySql => format!("{reference} ASC"),
        })
    }

    /// Whether a computed select item ends in the alias naming `column`.
    fn has_alias(&self, tokens: &Range<usize>, column: usize) -> bool {
        if tokens.len() < 2 || self.punct(tokens.end - 2, '.') {
            return false;
        }
        let last = tokens.end - 1;
        let alias = self
            .identifier(last)
            .unwrap_or_else(|| self.key(self.source(last).trim_matches(['\'', '"'])));
        alias == self.keys[column]
    }

    fn add(&self, column: usize, unique_key: &[usize]) -> Option<SqlEdit> {
        let term = self.new_term(column)?;
        let (at, text) = if self.order_by.is_some() {
            match self.key_block(unique_key) {
                Some(first) => (self.start_of(first), format!("{term}, ")),
                None => (self.end_of(self.raw.len() - 1), format!(", {term}")),
            }
        } else {
            let start = self.tokens[self.statement.start].start;
            let end = self.tokens[self.statement.end - 1].end;
            let separator = if self.sql[start..end].contains('\n') {
                '\n'
            } else {
                ' '
            };
            (
                self.tokens[self.body_last].end,
                format!("{separator}ORDER BY {term}"),
            )
        };
        Some(SqlEdit {
            range: at..at,
            text,
        })
    }

    /// First entry of the trailing terms that are exactly `unique_key`.
    fn key_block(&self, unique_key: &[usize]) -> Option<usize> {
        if unique_key.is_empty() || self.set_operation || self.relation.is_none() {
            return None;
        }
        let first = self.terms.len().checked_sub(unique_key.len())?;
        let block = &self.terms[first..];
        unique_key
            .iter()
            .all(|&key| block.iter().any(|term| term.column == Some(key)))
            .then(|| block[0].raw.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RowsRequest, SortSpec, TableRef};
    use crate::rows_sql::editor_rows_sql;
    use SortDirection::{Asc, Desc};
    use SqlDialect::{MySql, Postgres};

    const DIALECTS: [SqlDialect; 2] = [Postgres, MySql];

    fn names(columns: &[&str]) -> Vec<String> {
        columns.iter().map(|c| c.to_string()).collect()
    }

    fn sort(sql: &str, columns: &[&str], dialect: SqlDialect) -> Option<Vec<SortTermInfo>> {
        statement_sort(sql, &names(columns), dialect)
    }

    fn info(column: impl Into<Option<usize>>, direction: SortDirection) -> SortTermInfo {
        SortTermInfo {
            column: column.into(),
            direction,
        }
    }

    fn toggle_with(
        sql: &str,
        columns: &[&str],
        column: usize,
        key: &[usize],
        dialect: SqlDialect,
    ) -> String {
        let edit = toggle_statement_sort(sql, &names(columns), column, key, dialect)
            .unwrap_or_else(|| panic!("no edit for column {column}: {sql}"));
        let mut out = sql.to_string();
        out.replace_range(edit.range, &edit.text);
        out
    }

    fn toggle(sql: &str, columns: &[&str], column: usize, dialect: SqlDialect) -> String {
        toggle_with(sql, columns, column, &[], dialect)
    }

    const EXAMPLE: &str = "SELECT *\nFROM \"public\".\"django_migrations\" AS t\n\
                           ORDER BY t.\"id\" ASC NULLS LAST\nLIMIT 500;";
    const COLUMNS: &[&str] = &["id", "app", "name"];

    #[test]
    fn example_cycles_through_asc_desc_off() {
        for key in [&[0usize][..], &[]] {
            assert_eq!(sort(EXAMPLE, COLUMNS, Postgres), Some(vec![info(0, Asc)]));
            let desc = toggle_with(EXAMPLE, COLUMNS, 0, key, Postgres);
            assert_eq!(desc, EXAMPLE.replace("ASC", "DESC"));
            let off = toggle_with(&desc, COLUMNS, 0, key, Postgres);
            assert_eq!(
                off,
                "SELECT *\nFROM \"public\".\"django_migrations\" AS t\nLIMIT 500;"
            );
            assert_eq!(sort(&off, COLUMNS, Postgres), Some(vec![]));
            assert_eq!(toggle_with(&off, COLUMNS, 0, key, Postgres), EXAMPLE);
        }
        assert_eq!(
            toggle_with(EXAMPLE, COLUMNS, 2, &[0], Postgres),
            EXAMPLE.replace("ORDER BY ", "ORDER BY t.\"name\" ASC NULLS LAST, ")
        );
        assert_eq!(
            toggle_with(EXAMPLE, COLUMNS, 2, &[], Postgres),
            EXAMPLE.replace("LAST\n", "LAST, t.\"name\" ASC NULLS LAST\n")
        );
    }

    #[test]
    fn inserts_before_limit_offset_fetch_semicolon_and_comment() {
        let pg = " ORDER BY \"a\" ASC NULLS LAST";
        let my = " ORDER BY (`a` IS NULL), `a` ASC";
        for (dialect, order) in [(Postgres, pg), (MySql, my)] {
            for (head, tail) in [
                ("SELECT * FROM t", ""),
                ("SELECT * FROM t", ";"),
                ("SELECT * FROM t", " LIMIT 5"),
                ("SELECT * FROM t", " LIMIT 5 OFFSET 2;"),
                ("SELECT * FROM t", " -- note"),
                ("SELECT * FROM t", "; -- note"),
                ("SELECT * FROM t", " /* x */ LIMIT 1"),
            ] {
                let sql = format!("{head}{tail}");
                assert_eq!(
                    toggle(&sql, &["a"], 0, dialect),
                    format!("{head}{order}{tail}")
                );
            }
        }
        for tail in [
            " OFFSET 2",
            " OFFSET 2 LIMIT 3",
            " FETCH FIRST 3 ROWS ONLY",
            " OFFSET 1 ROWS FETCH NEXT 3 ROWS ONLY",
        ] {
            let sql = format!("SELECT * FROM t{tail}");
            assert_eq!(
                toggle(&sql, &["a"], 0, Postgres),
                format!("SELECT * FROM t{pg}{tail}")
            );
            assert_eq!(sort(&sql, &["a"], MySql), None);
        }
        assert_eq!(
            toggle("SELECT *\nFROM t -- c\nLIMIT 1", &["a"], 0, Postgres),
            "SELECT *\nFROM t\nORDER BY \"a\" ASC NULLS LAST -- c\nLIMIT 1"
        );
    }

    #[test]
    fn removal_keeps_comments_before_the_clause() {
        assert_eq!(
            toggle(
                "SELECT * FROM t -- c\nORDER BY a DESC\nLIMIT 1",
                &["a"],
                0,
                Postgres
            ),
            "SELECT * FROM t -- c\n\nLIMIT 1"
        );
        assert_eq!(
            toggle("SELECT * FROM t ORDER BY a DESC;", &["a"], 0, MySql),
            "SELECT * FROM t;"
        );
    }

    #[test]
    fn ignores_nested_and_quoted_order_by() {
        for dialect in DIALECTS {
            let mut statements = vec![
                "SELECT 'ORDER BY x' AS a FROM t",
                "SELECT a FROM t -- ORDER BY a",
                "SELECT a FROM t /* ORDER BY a */",
                "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 1) s",
                "WITH c AS (SELECT a FROM t ORDER BY a) SELECT a FROM c",
                "SELECT row_number() OVER (ORDER BY x) AS a FROM t",
                "SELECT sum(x) OVER w AS a FROM t WINDOW w AS (ORDER BY x)",
                "SELECT group_concat(x ORDER BY x) AS a FROM t",
                "SELECT x IS DISTINCT FROM y AS a FROM t",
            ];
            if dialect == Postgres {
                statements.push("SELECT $$ ORDER BY x $$ AS a");
                statements
                    .push("SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY x) AS a FROM t");
            }
            for sql in statements {
                assert_eq!(sort(sql, &["a"], dialect), Some(vec![]), "{sql}");
                let sorted = toggle(sql, &["a"], 0, dialect);
                assert_eq!(
                    sort(&sorted, &["a"], dialect),
                    Some(vec![info(0, Asc)]),
                    "{sorted}"
                );
                assert!(sorted.starts_with(&sql[..10]), "{sorted}");
            }
        }
    }

    #[test]
    fn set_operations_sort_the_whole_statement() {
        for op in ["UNION", "UNION ALL", "INTERSECT", "EXCEPT"] {
            let sql = format!("SELECT x AS a, y FROM t {op} SELECT 1, 2");
            assert_eq!(
                toggle_with(&sql, &["a", "y"], 0, &[1], Postgres),
                format!("{sql} ORDER BY \"a\" ASC NULLS LAST")
            );
            assert_eq!(
                toggle(&sql, &["a", "y"], 1, MySql),
                format!("{sql} ORDER BY `y` ASC")
            );
            // `x` is a select item, not an output name.
            let by_item = format!("{sql} ORDER BY x, 2 DESC");
            assert_eq!(
                sort(&by_item, &["a", "y"], Postgres),
                Some(vec![info(None, Asc), info(1, Desc)])
            );
        }
    }

    #[test]
    fn duplicate_join_names_use_ordinals_and_item_references() {
        let sql = "SELECT a.id, b.id FROM a JOIN b ON a.x = b.x";
        let columns = &["id", "id"];
        for (dialect, term) in [(Postgres, "2 ASC NULLS LAST"), (MySql, "2 ASC")] {
            assert_eq!(
                toggle(sql, columns, 1, dialect),
                format!("{sql} ORDER BY {term}")
            );
            assert_eq!(
                sort(&format!("{sql} ORDER BY b.id DESC, id"), columns, dialect),
                Some(vec![info(1, Desc), info(None, Asc)])
            );
        }
        let star = "SELECT * FROM a, b";
        assert_eq!(
            toggle(star, columns, 0, Postgres),
            "SELECT * FROM a, b ORDER BY 1 ASC NULLS LAST"
        );
    }

    #[test]
    fn swapped_aliases_stay_distinct() {
        let sql = "SELECT a AS b, b AS a FROM t";
        let columns = &["b", "a"];
        for dialect in DIALECTS {
            assert_eq!(
                sort(&format!("{sql} ORDER BY a, t.a DESC"), columns, dialect),
                Some(vec![info(1, Asc), info(0, Desc)])
            );
            for column in [0, 1] {
                let sorted = toggle(sql, columns, column, dialect);
                assert_eq!(
                    sort(&sorted, columns, dialect),
                    Some(vec![info(column, Asc)]),
                    "{sorted}"
                );
            }
        }
        assert_eq!(
            toggle(sql, columns, 0, MySql),
            format!("{sql} ORDER BY `b` ASC")
        );
    }

    #[test]
    fn mysql_item_references_and_computed_columns() {
        let sql = "SELECT u.name AS n, count(*), sum(x) total, 1 + 2 FROM u";
        let columns = &["n", "count(*)", "total", "1 + 2"];
        for (column, term) in [
            (0, "(u.name IS NULL), u.name ASC"),
            (1, "2 ASC"),
            (2, "`total` ASC"),
            (3, "4 ASC"),
        ] {
            assert_eq!(
                toggle(sql, columns, column, MySql),
                format!("{sql} ORDER BY {term}")
            );
        }
        assert_eq!(
            toggle(sql, columns, 1, Postgres),
            format!("{sql} ORDER BY \"count(*)\" ASC NULLS LAST")
        );
    }

    #[test]
    fn expressions_ordinals_and_nulls_clauses() {
        let sql = "SELECT a, b FROM t ORDER BY lower(a), 2 NULLS FIRST, ARRAY[a, b]";
        assert_eq!(
            sort(sql, &["a", "b"], Postgres),
            Some(vec![info(None, Asc), info(1, Asc), info(None, Asc)])
        );
        assert_eq!(
            toggle(sql, &["a", "b"], 1, Postgres),
            sql.replace("2 NULLS", "2 DESC NULLS")
        );
        assert_eq!(
            toggle(
                "SELECT a, b FROM t ORDER BY lower(a), 2 DESC NULLS FIRST, random()",
                &["a", "b"],
                1,
                Postgres
            ),
            "SELECT a, b FROM t ORDER BY lower(a), random()"
        );
        assert_eq!(
            sort("SELECT a FROM t ORDER BY a USING >", &["a"], Postgres),
            Some(vec![info(None, Asc)])
        );
        assert_eq!(
            sort("SELECT a FROM t ORDER BY 9, 1.5", &["a"], Postgres),
            Some(vec![info(None, Asc), info(None, Asc)])
        );
    }

    #[test]
    fn multi_sort_removes_the_right_entries() {
        let columns = &["a", "b", "c"];
        let sql = "SELECT * FROM t ORDER BY a DESC, b, c DESC";
        assert_eq!(
            toggle(sql, columns, 0, Postgres),
            "SELECT * FROM t ORDER BY b, c DESC"
        );
        assert_eq!(
            toggle(sql, columns, 2, Postgres),
            "SELECT * FROM t ORDER BY a DESC, b"
        );
        assert_eq!(
            toggle(sql, columns, 1, Postgres),
            "SELECT * FROM t ORDER BY a DESC, b DESC, c DESC"
        );
        // Repeated columns count once and are removed together.
        let repeated = "SELECT * FROM t ORDER BY a DESC, b, a, c";
        assert_eq!(
            sort(repeated, columns, Postgres),
            Some(vec![info(0, Desc), info(1, Asc), info(2, Asc)])
        );
        assert_eq!(
            toggle(repeated, columns, 0, Postgres),
            "SELECT * FROM t ORDER BY b, c"
        );

        let my = "SELECT * FROM t ORDER BY (a IS NULL), a DESC, (`b` IS NULL), b";
        assert_eq!(
            sort(my, columns, MySql),
            Some(vec![info(0, Desc), info(1, Asc)])
        );
        assert_eq!(
            toggle(my, columns, 0, MySql),
            "SELECT * FROM t ORDER BY (`b` IS NULL), b"
        );
        assert_eq!(toggle(my, columns, 1, MySql), format!("{my} DESC"));
    }

    #[test]
    fn composite_key_block_stays_last() {
        let columns = &["a", "b", "c"];
        let sql = "SELECT * FROM t ORDER BY b DESC, a";
        assert_eq!(
            toggle_with(sql, columns, 2, &[0, 1], Postgres),
            "SELECT * FROM t ORDER BY \"c\" ASC NULLS LAST, b DESC, a"
        );
        assert_eq!(
            toggle_with(sql, columns, 2, &[0, 1], MySql),
            "SELECT * FROM t ORDER BY (`c` IS NULL), `c` ASC, b DESC, a"
        );
        // Only part of the key, or a join: append.
        for sql in [
            "SELECT * FROM t ORDER BY a",
            "SELECT * FROM t JOIN u USING (a) ORDER BY b, a",
        ] {
            assert_eq!(
                toggle_with(sql, columns, 2, &[0, 1], Postgres),
                format!("{sql}, \"c\" ASC NULLS LAST")
            );
        }
    }

    #[test]
    fn hostile_identifiers_are_quoted() {
        for name in [
            "we\"ir`d",
            "a\"; DROP TABLE x; --`",
            "order",
            "x'y\\",
            "a b\n--",
        ] {
            for dialect in DIALECTS {
                for head in ["SELECT * FROM t", "SELECT * FROM t AS \"q\""] {
                    if dialect == MySql && head.contains('"') {
                        continue;
                    }
                    let sorted = toggle(head, &[name], 0, dialect);
                    assert_eq!(
                        sort(&sorted, &[name], dialect),
                        Some(vec![info(0, Asc)]),
                        "{sorted}"
                    );
                    assert_eq!(split_statements_with(&sorted, dialect).len(), 1);
                }
            }
        }
        assert!(
            toggle_statement_sort("SELECT * FROM t", &names(&["a\0"]), 0, &[], Postgres).is_none()
        );
        // Unquoted names fold to lower case in PostgreSQL only.
        let sql = "SELECT * FROM t ORDER BY Name";
        assert_eq!(sort(sql, &["Name"], Postgres), Some(vec![info(None, Asc)]));
        assert_eq!(sort(sql, &["Name"], MySql), Some(vec![info(0, Asc)]));
    }

    #[test]
    fn unavailable_cases() {
        for sql in [
            "",
            "SELECT 1; SELECT 2",
            "DELETE FROM t",
            "SELECT * INTO u FROM t",
            "WITH c AS (DELETE FROM t RETURNING *) SELECT * FROM c",
            "VALUES (1)",
            "SHOW search_path",
            "EXPLAIN SELECT 1",
            "(SELECT 1)",
            "SELECT DISTINCT ON (a) a FROM t",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t LOCK IN SHARE MODE",
            "SELECT * FROM t USE INDEX FOR ORDER BY (i)",
            "SELECT * FROM t ORDER BY a ORDER BY a",
            "SELECT * FROM t ORDER BY a,",
        ] {
            for dialect in DIALECTS {
                assert_eq!(sort(sql, &["a"], dialect), None, "{sql}");
                assert!(toggle_statement_sort(sql, &names(&["a"]), 0, &[], dialect).is_none());
            }
        }
        for sql in [
            "SELECT * FROM t PROCEDURE analyse()",
            "SELECT /*! SQL_NO_CACHE */ * FROM t",
            "SELECT * FROM t /*M! ORDER BY a */",
            "SELECT * FROM t OFFSET 1",
        ] {
            assert_eq!(sort(sql, &["a"], MySql), None, "{sql}");
        }
        for dialect in DIALECTS {
            assert_eq!(sort("SELECT 1", &[], dialect), None);
            assert!(toggle_statement_sort("SELECT 1", &names(&["a"]), 1, &[], dialect).is_none());
        }
    }

    #[test]
    fn round_trips_editor_rows_sql() {
        for dialect in DIALECTS {
            let columns = names(&["id", "status"]);
            let request = RowsRequest {
                table: TableRef {
                    schema: "public".into(),
                    name: "orders".into(),
                },
                offset: 500,
                limit: 500,
                sort: vec![SortSpec {
                    column: "status".into(),
                    direction: Desc,
                }],
                quick_filter: Some("a_b".into()),
            };
            let build = |request: &RowsRequest| {
                editor_rows_sql(dialect, request, &columns, &names(&["id"])).expect("sql")
            };
            let columns_ref = &["id", "status"];

            let sorted = build(&request);
            assert_eq!(
                sort(&sorted, columns_ref, dialect),
                Some(vec![info(1, Desc)])
            );
            let mut unsorted = request.clone();
            unsorted.sort.clear();
            let by_key = build(&unsorted);
            assert_eq!(
                sort(&by_key, columns_ref, dialect),
                Some(vec![info(0, Asc)])
            );

            let off = toggle_with(&sorted, columns_ref, 1, &[0], dialect);
            assert!(!off.contains("ORDER BY"), "{off}");
            let asc = toggle_with(&off, columns_ref, 1, &[0], dialect);
            assert_eq!(asc, sorted.replace("DESC", "ASC"));
            assert_eq!(toggle_with(&asc, columns_ref, 1, &[0], dialect), sorted);

            let both = toggle_with(&by_key, columns_ref, 1, &[0], dialect);
            assert_eq!(
                sort(&both, columns_ref, dialect),
                Some(vec![info(1, Asc), info(0, Asc)])
            );
        }
    }
}
