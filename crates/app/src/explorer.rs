//! Schema explorer state (port of `src/stores/explorerStore.ts`).
//!
//! Holds the schemas and tables of the active session, the selected schema, the
//! table filter and the selected table row. Filtering is a derived cache: the table
//! list and the filter string are `Tracked`, and [`Explorer::visible_rows`] runs a
//! `Selector<Vec<usize>>` so unrelated view rebuilds (hover, dialogs, typing that
//! does not change the result) reuse the cached index list without rescanning rows.

use std::rc::Rc;

use db_core::{SchemaInfo, TableInfo, TableKind, TableRef};
use rune::{Selector, TextEdit, Tracked};
use rune_kit::{MenuState, SelectState};
use uuid::Uuid;

use crate::tokens::table_kind_order;

/// Key identifying a relation row (`schema.name`).
pub fn table_key(schema: &str, name: &str) -> String {
    format!("{schema}.{name}")
}

/// Case-insensitive substring match range as UTF-8 byte offsets into `name`.
/// Returns `None` when `needle` is empty or missing.
///
/// Matching lowercases character by character and maps the match back to the
/// original `name`, so case folding that changes byte (or char) lengths (for
/// example `İ` -> `i` + combining dot, or `ẞ` -> `ß`) cannot shift the range or
/// split a character boundary.
pub fn highlight_range(name: &str, needle: &str) -> Option<(usize, usize)> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let needle_lower: String = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_lower.is_empty() {
        return None;
    }

    // Lowercase `name`, recording for each lowercase run which original
    // character produced it: (lower_start, lower_end, orig_start, orig_end).
    let mut lower = String::with_capacity(name.len());
    let mut map: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (orig_start, ch) in name.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        let lower_start = lower.len();
        for lower_ch in ch.to_lowercase() {
            lower.push(lower_ch);
        }
        if lower.len() > lower_start {
            map.push((lower_start, lower.len(), orig_start, orig_end));
        }
    }

    let match_start = lower.find(&needle_lower)?;
    let match_end = match_start + needle_lower.len();
    let (_, _, start, _) = map.iter().find(|&&(lower_start, lower_end, _, _)| {
        lower_start <= match_start && match_start < lower_end
    })?;
    let (_, _, _, end) = map.iter().rev().find(|&&(lower_start, lower_end, _, _)| {
        lower_start < match_end && match_end <= lower_end
    })?;
    let start = *start;
    let end = *end;
    if !name.is_char_boundary(start) || !name.is_char_boundary(end) || end <= start {
        return None;
    }
    Some((start, end))
}

/// Every match of each whitespace-separated token of `query` in `text`, as sorted,
/// non-overlapping UTF-8 byte ranges (touching and overlapping matches merge).
pub fn highlight_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    let mut found: Vec<(usize, usize)> = Vec::new();
    for token in query.split_whitespace() {
        let mut offset = 0;
        while let Some((start, end)) = highlight_range(&text[offset..], token) {
            found.push((offset + start, offset + end));
            offset += end;
        }
    }
    found.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(found.len());
    for (start, end) in found {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Table row highlight range for `needle` on `table.name` (matched text only).
pub fn table_highlight(table: &TableInfo, needle: &str) -> Option<(usize, usize)> {
    highlight_range(&table.name, needle)
}

pub fn table_key_of(table: &TableInfo) -> String {
    table_key(&table.schema, &table.name)
}

pub struct Explorer {
    pub schemas: Vec<SchemaInfo>,
    pub schemas_loading: bool,
    pub schemas_error: Option<String>,
    pub selected_schema: Option<String>,
    pub include_system: bool,

    pub tables: Tracked<Vec<TableInfo>>,
    pub tables_loading: bool,
    pub tables_error: Option<String>,
    /// Schema the current `tables` list belongs to.
    pub tables_schema: Option<String>,
    pub selected_table_key: Option<String>,

    pub filter: TextEdit,
    /// Tracked mirror of `filter.text`; updated in `sync_filter` on edits.
    pub filter_key: Tracked<String>,
    /// Cached indices into `tables` matching `filter_key`.
    pub visible: Selector<Vec<usize>>,
    pub schema_select: SelectState,
    /// Session actions menu (disconnect, backup/restore, manager).
    pub menu: MenuState,
    /// Sidebar section expand state (missing defaults to expanded, as in
    /// `expandedBySession` in `explorerStore.ts`).
    pub expanded: bool,
    /// Session these lists belong to (`None` when disconnected).
    pub session: Option<Uuid>,
}

impl Default for Explorer {
    fn default() -> Self {
        Self {
            schemas: Vec::new(),
            schemas_loading: false,
            schemas_error: None,
            selected_schema: None,
            include_system: false,
            tables: Tracked::new(Vec::new()),
            tables_loading: false,
            tables_error: None,
            tables_schema: None,
            selected_table_key: None,
            filter: TextEdit::default(),
            filter_key: Tracked::new(String::new()),
            visible: Selector::new(),
            schema_select: SelectState::default(),
            menu: MenuState::default(),
            expanded: true,
            session: None,
        }
    }
}

impl Explorer {
    /// Clear everything and bind the lists to a new session.
    pub fn reset_for_session(&mut self, session: Uuid) {
        self.session = Some(session);
        self.schemas.clear();
        self.schemas_loading = false;
        self.schemas_error = None;
        self.selected_schema = None;
        *self.tables = Vec::new();
        self.tables_loading = false;
        self.tables_error = None;
        self.tables_schema = None;
        self.selected_table_key = None;
        self.filter.replace_text("");
        *self.filter_key = String::new();
        self.schema_select.close();
        self.menu.close();
        self.expanded = true;
    }

    /// Clear everything (disconnected).
    pub fn clear(&mut self) {
        self.session = None;
        self.schemas.clear();
        self.schemas_loading = false;
        self.schemas_error = None;
        self.selected_schema = None;
        *self.tables = Vec::new();
        self.tables_loading = false;
        self.tables_error = None;
        self.tables_schema = None;
        self.selected_table_key = None;
        self.filter.replace_text("");
        *self.filter_key = String::new();
        self.schema_select.close();
        self.menu.close();
        self.expanded = true;
    }

    /// Clear the row filter (called when the schema changes).
    pub fn clear_filter(&mut self) {
        self.filter.replace_text("");
        *self.filter_key = String::new();
    }

    /// Mirror `filter.text` into the tracked key so the selector recomputes.
    pub fn sync_filter(&mut self) {
        *self.filter_key = self.filter.text.clone();
    }

    /// Store freshly loaded tables, sorted tables first, then views, matviews and
    /// foreign tables; ties break case-insensitively by name.
    pub fn set_tables(&mut self, mut tables: Vec<TableInfo>) {
        tables.sort_by(|a, b| {
            let rank = table_kind_order(a.kind).cmp(&table_kind_order(b.kind));
            rank.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });
        if let Some(key) = &self.selected_table_key
            && !tables.iter().any(|table| table_key_of(table) == *key)
        {
            self.selected_table_key = None;
        }
        *self.tables = tables;
    }

    /// Indices into `tables` matching the current filter, cached behind `Selector`.
    pub fn visible_rows(&self) -> Rc<Vec<usize>> {
        self.visible.get(|| {
            let needle = self.filter_key.trim().to_lowercase();
            if needle.is_empty() {
                return (0..self.tables.len()).collect();
            }
            self.tables
                .iter()
                .enumerate()
                .filter(|(_, table)| table.name.to_lowercase().contains(&needle))
                .map(|(index, _)| index)
                .collect()
        })
    }

    pub fn table_by_key(&self, key: &str) -> Option<&TableInfo> {
        self.tables.iter().find(|table| table_key_of(table) == key)
    }

    pub fn selected_table(&self) -> Option<&TableInfo> {
        let key = self.selected_table_key.as_deref()?;
        self.table_by_key(key)
    }

    /// Selected table as a `(TableRef, estimated_rows)` pair for opening a tab.
    pub fn selected_table_ref(&self) -> Option<(TableRef, Option<i64>)> {
        let table = self.selected_table()?;
        Some((
            TableRef {
                schema: table.schema.clone(),
                name: table.name.clone(),
            },
            table.estimated_rows,
        ))
    }

    /// Current filter needle (trimmed, lowercased) used for highlighting.
    pub fn filter_needle(&self) -> String {
        self.filter_key.trim().to_lowercase()
    }

    /// Move the selection by `delta` through the filtered rows (clamped).
    /// Returns the newly selected table key.
    pub fn move_selection(&mut self, delta: i32) -> Option<String> {
        let visible = self.visible_rows();
        if visible.is_empty() {
            return None;
        }
        let current = self.selected_table_key.as_deref().and_then(|key| {
            visible
                .iter()
                .position(|&index| table_key_of(&self.tables[index]) == key)
        });
        let next_index = match current {
            Some(index) => (index as i32 + delta).clamp(0, visible.len() as i32 - 1) as usize,
            None if delta > 0 => 0,
            None => visible.len() - 1,
        };
        let key = table_key_of(&self.tables[visible[next_index]]);
        self.selected_table_key = Some(key.clone());
        Some(key)
    }

    /// Select the first visible row, if any.
    pub fn select_first(&mut self) -> Option<String> {
        let visible = self.visible_rows();
        let index = *visible.first()?;
        let key = table_key_of(&self.tables[index]);
        self.selected_table_key = Some(key.clone());
        Some(key)
    }

    /// Whether a table kind is a view-like relation (used in labels).
    pub fn is_view_kind(kind: TableKind) -> bool {
        matches!(kind, TableKind::View | TableKind::MaterializedView)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::TableInfo;

    fn table(name: &str, kind: TableKind) -> TableInfo {
        TableInfo {
            schema: "public".into(),
            name: name.into(),
            kind,
            estimated_rows: Some(100),
            size_bytes: Some(16_384),
            comment: None,
        }
    }

    #[test]
    fn filter_narrows_visible_rows_and_caches() {
        let mut explorer = Explorer::default();
        explorer.set_tables(vec![
            table("users", TableKind::Table),
            table("orders", TableKind::Table),
            table("order_items", TableKind::Table),
            table("active_orders", TableKind::View),
        ]);
        let all = explorer.visible_rows();
        assert_eq!(all.len(), 4);
        // Cached: same Rc while nothing tracked changed.
        assert!(Rc::ptr_eq(&all, &explorer.visible_rows()));

        explorer.filter.replace_text("ORDER");
        explorer.sync_filter();
        let filtered = explorer.visible_rows();
        let names: Vec<&str> = filtered
            .iter()
            .map(|&i| explorer.tables[i].name.as_str())
            .collect();
        assert_eq!(names, vec!["order_items", "orders", "active_orders"]);
        assert!(!Rc::ptr_eq(&all, &filtered));

        // Clearing the filter returns to the full list.
        explorer.filter.replace_text("");
        explorer.sync_filter();
        assert_eq!(explorer.visible_rows().len(), 4);
    }

    #[test]
    fn set_tables_sorts_tables_before_views_alphabetically() {
        let mut explorer = Explorer::default();
        explorer.set_tables(vec![
            table("b_view", TableKind::View),
            table("zeta", TableKind::Table),
            table("alpha", TableKind::Table),
            table("mat", TableKind::MaterializedView),
        ]);
        let names: Vec<&str> = explorer.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zeta", "b_view", "mat"]);
    }

    #[test]
    fn highlight_range_finds_case_insensitive_substring() {
        assert_eq!(highlight_range("order_items", "ORDER"), Some((0, 5)));
        assert_eq!(highlight_range("active_orders", "order"), Some((7, 12)));
        assert_eq!(highlight_range("users", "xyz"), None);
        assert_eq!(highlight_range("users", "  "), None);
        let table = table("order_items", TableKind::Table);
        assert_eq!(table_highlight(&table, "items"), Some((6, 11)));
    }

    #[test]
    fn highlight_ranges_cover_every_token_and_merge_overlaps() {
        assert_eq!(
            highlight_ranges("Open data: public.data", "DATA"),
            vec![(5, 9), (18, 22)]
        );
        assert_eq!(
            highlight_ranges("Open data: public.users", "users open"),
            vec![(0, 4), (18, 23)]
        );
        assert_eq!(highlight_ranges("orders", "order rders"), vec![(0, 6)]);
        assert_eq!(highlight_ranges("Über_Öl", "ö"), vec![(6, 8)]);
        assert!(highlight_ranges("users", "  ").is_empty());
        assert!(highlight_ranges("users", "usrs").is_empty());
    }

    #[test]
    fn highlight_range_maps_back_to_original_byte_offsets() {
        // Underscore prefix must stay outside the matched word.
        let (start, end) = highlight_range("active_orders", "order").unwrap();
        assert_eq!(&"active_orders"[start..end], "order");

        // Non-ASCII name whose lowercase form has a different byte length
        // (İ = 2 bytes -> i + combining dot = 3 bytes).
        let (start, end) = highlight_range("İzmir_orders", "ORDER").unwrap();
        assert_eq!(&"İzmir_orders"[start..end], "order");
        assert_eq!(highlight_range("İzmir_orders", "order"), Some((7, 12)));

        // Mixed-case name whose lowercase form is shorter (ẞ = 3 bytes -> ß = 2).
        let (start, end) = highlight_range("STRAẞE_Orders", "order").unwrap();
        assert_eq!(&"STRAẞE_Orders"[start..end], "Order");
        assert_eq!(highlight_range("STRAẞE_Orders", "order"), Some((9, 14)));

        // A match inside a multi-char lowercase expansion covers the whole
        // original character instead of splitting it.
        let (start, end) = highlight_range("İzmir", "i").unwrap();
        assert_eq!(&"İzmir"[start..end], "İ");

        // Mixed-case ASCII.
        let (start, end) = highlight_range("Über_Orders", "orders").unwrap();
        assert_eq!(&"Über_Orders"[start..end], "Orders");
    }

    #[test]
    fn selection_moves_through_filtered_rows() {
        let mut explorer = Explorer::default();
        explorer.set_tables(vec![
            table("alpha", TableKind::Table),
            table("beta", TableKind::Table),
            table("gamma", TableKind::Table),
        ]);
        assert_eq!(explorer.move_selection(1).as_deref(), Some("public.alpha"));
        assert_eq!(explorer.move_selection(1).as_deref(), Some("public.beta"));
        assert_eq!(explorer.move_selection(1).as_deref(), Some("public.gamma"));
        assert_eq!(explorer.move_selection(1).as_deref(), Some("public.gamma"));
        explorer.filter.replace_text("be");
        explorer.sync_filter();
        // "public.beta" is still selected and visible.
        assert_eq!(explorer.move_selection(1).as_deref(), Some("public.beta"));
    }
}
