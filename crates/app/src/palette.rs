//! Command palette model (port of `src/components/palette/CommandPalette.tsx`).
//!
//! Pure item building, fuzzy scoring and ordering live here so they are testable
//! without a window. The view renders the results with a rune-kit `PopupList`
//! inside a `Dialog`; the search field is a rune-kit `TextInput`.

use std::fmt::Display;

use db_core::{ExportFormat, TableRef};
use rune::{Icon, TextEdit};
use rune_i18n::Key;
use rune_theme_opencode::icons;
use uuid::Uuid;

use crate::backup::{BackupDialogTab, backup_supported};
use crate::explorer::table_key_of;
use crate::i18n::{EN, I18N};
use crate::manager::db_kind_label;
use crate::state::AppState;
use crate::tabs::TabKind as DocumentTabKind;
use crate::theme::ThemeMode;
use crate::tokens::{db_kind_icon, table_kind_icon, table_kind_label_in};
use crate::ui::system_schema_label;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PaletteGroup {
    Actions,
    Connections,
    Queries,
    Tables,
}

impl PaletteGroup {
    pub fn label(self) -> &'static str {
        let key = match self {
            PaletteGroup::Actions => tkey!("shell.palette.group.actions"),
            PaletteGroup::Connections => tkey!("shell.palette.group.connections"),
            PaletteGroup::Queries => tkey!("shell.palette.group.queries"),
            PaletteGroup::Tables => tkey!("shell.palette.group.tables"),
        };
        I18N.text(key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    NewSqlTab,
    OpenSettings,
    OpenConnectionManager,
    ToggleTheme,
    RefreshSchema,
    ToggleSystemSchemas,
    DisconnectActive,
    ConnectProfile(Uuid),
    SwitchSession(Uuid),
    OpenTable {
        table: TableRef,
        kind: DocumentTabKind,
        estimated_rows: Option<i64>,
    },
    SqlRun,
    SqlCancel,
    SqlExport(ExportFormat),
    OpenBackup(BackupDialogTab),
    SaveQuery,
    RenameQueryTab,
    SavedQueries,
    OpenSavedQuery(Uuid),
}

#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub id: String,
    pub group: PaletteGroup,
    pub label: String,
    pub detail: Option<String>,
    pub keywords: String,
    pub shortcut: Option<Vec<String>>,
    pub icon: &'static Icon,
    pub action: PaletteAction,
}

#[derive(Default)]
pub struct PaletteState {
    pub query: TextEdit,
    pub active: usize,
}

/// Platform's primary shortcut modifier label (`⌘` on macOS, `Ctrl` elsewhere).
pub fn mod_label() -> &'static str {
    mod_label_in(I18N.locale())
}

/// [`mod_label`] in `locale`.
fn mod_label_in(locale: usize) -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        I18N.text_in(locale, tkey!("common.key.ctrl"))
    }
}

/// The search keywords of an item: the English ones, followed by those of
/// `locale`, so that both languages find it.
fn keywords_in(locale: usize, key: Key, args: &[(&str, &dyn Display)]) -> String {
    let render = |locale| rune_i18n::render(I18N.text_in(locale, key), args);
    if locale == EN {
        render(EN)
    } else {
        format!("{} {}", render(EN), render(locale))
    }
}

/// Case-insensitive substring match with a subsequence (fuzzy) fallback. Returns
/// `None` when the query does not match. Port of `fuzzyScore`.
pub fn fuzzy_score(haystack: &str, query: &str) -> Option<i32> {
    let haystack = haystack.to_lowercase();
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some(1);
    }
    let tokens: Vec<&str> = query.split_whitespace().filter(|t| !t.is_empty()).collect();
    let mut score: i32 = 0;
    for token in tokens {
        if let Some(index) = haystack.find(token) {
            score += 100 - (index as i32).min(50);
            continue;
        }
        let mut cursor = 0usize;
        let mut gaps: i32 = 0;
        for ch in token.chars() {
            let found = haystack[cursor..].find(ch).map(|offset| cursor + offset);
            let found = found?;
            gaps += (found - cursor) as i32;
            cursor = found + ch.len_utf8();
        }
        score += (40 - gaps).max(1);
    }
    Some(score)
}

/// Indices into `items` matching `query`, ordered like the reference component:
/// with a query, best score first and ties by group order; with an empty query,
/// fixed group order (Actions, Connections, Saved queries, Tables & Views) and
/// original order. Saved queries and tables are each capped to the first 10
/// entries when the query is empty. At most 100 results are returned.
pub fn filter_items(items: &[PaletteItem], query: &str) -> Vec<usize> {
    let empty_query = query.trim().is_empty();
    let mut scored: Vec<(usize, i32, usize)> = Vec::new();
    for (order, item) in items.iter().enumerate() {
        let haystack = format!(
            "{} {} {}",
            item.label,
            item.keywords,
            item.detail.as_deref().unwrap_or("")
        );
        let Some(score) = fuzzy_score(&haystack, query) else {
            continue;
        };
        scored.push((order, score, order));
    }
    scored.sort_by(|a, b| {
        if !empty_query {
            let diff = b.1.cmp(&a.1);
            if diff != std::cmp::Ordering::Equal {
                return diff;
            }
        }
        let group_diff = items[a.0].group.cmp(&items[b.0].group);
        if group_diff != std::cmp::Ordering::Equal {
            return group_diff;
        }
        a.2.cmp(&b.2)
    });
    let mut out = Vec::new();
    let mut table_count = 0usize;
    let mut query_count = 0usize;
    for (index, _, _) in scored {
        if empty_query {
            let count = match items[index].group {
                PaletteGroup::Tables => Some(&mut table_count),
                PaletteGroup::Queries => Some(&mut query_count),
                PaletteGroup::Actions | PaletteGroup::Connections => None,
            };
            if let Some(count) = count {
                *count += 1;
                if *count > 10 {
                    continue;
                }
            }
        }
        out.push(index);
        if out.len() >= 100 {
            break;
        }
    }
    out
}

/// Build the palette items for the current app state, in reference order.
pub fn build_items(s: &AppState) -> Vec<PaletteItem> {
    build_items_in(s, I18N.locale())
}

/// [`build_items`] in `locale`.
fn build_items_in(s: &AppState, locale: usize) -> Vec<PaletteItem> {
    let text = |key: Key| I18N.text_in(locale, key).to_owned();
    let fill = |key: Key, args: &[(&str, &dyn Display)]| {
        rune_i18n::render(I18N.text_in(locale, key), args)
    };
    let words = |key: Key| keywords_in(locale, key, &[]);
    let mut items: Vec<PaletteItem> = Vec::new();
    let mod_ = mod_label_in(locale).to_string();
    let active = s.active_session();

    if let Some(session) = active {
        let profile_name = session.profile_name.clone();
        items.push(PaletteItem {
            id: "action:new-sql".into(),
            group: PaletteGroup::Actions,
            label: text(tkey!("shell.palette.new_sql.label")),
            detail: Some(fill(
                tkey!("shell.palette.new_sql.detail"),
                &[("profile", &profile_name)],
            )),
            keywords: words(tkey!("shell.palette.new_sql.keywords")),
            shortcut: Some(vec![mod_.clone(), "T".into()]),
            icon: &icons::NEW_SESSION,
            action: PaletteAction::NewSqlTab,
        });

        if let Some(tab) = s.active_tab()
            && tab.kind == DocumentTabKind::Sql
            && s.sql_tabs.contains_key(&tab.id)
        {
            let tab_title = tab.title.clone();
            let tab_id = tab.id.clone();
            let _ = tab_id;
            items.push(PaletteItem {
                id: "action:sql-run".into(),
                group: PaletteGroup::Actions,
                label: text(tkey!("shell.palette.run.label")),
                detail: Some(tab_title.clone()),
                keywords: words(tkey!("shell.palette.run.keywords")),
                shortcut: Some(vec![mod_.clone(), text(tkey!("common.key.enter"))]),
                icon: &crate::tokens::PLAY,
                action: PaletteAction::SqlRun,
            });
            items.push(PaletteItem {
                id: "action:sql-cancel".into(),
                group: PaletteGroup::Actions,
                label: text(tkey!("shell.palette.cancel_query.label")),
                detail: Some(text(tkey!("shell.palette.cancel_query.detail"))),
                keywords: words(tkey!("shell.palette.cancel_query.keywords")),
                shortcut: Some(vec!["Esc".into()]),
                icon: &icons::STOP,
                action: PaletteAction::SqlCancel,
            });
            items.push(PaletteItem {
                id: "action:sql-export-csv".into(),
                group: PaletteGroup::Actions,
                label: text(tkey!("shell.palette.export_csv.label")),
                detail: Some("query_export".into()),
                keywords: words(tkey!("shell.palette.export_csv.keywords")),
                shortcut: None,
                icon: &icons::DOWNLOAD,
                action: PaletteAction::SqlExport(ExportFormat::Csv),
            });
            items.push(PaletteItem {
                id: "action:sql-export-json".into(),
                group: PaletteGroup::Actions,
                label: text(tkey!("shell.palette.export_json.label")),
                detail: Some("query_export".into()),
                keywords: words(tkey!("shell.palette.export_json.keywords")),
                shortcut: None,
                icon: &icons::CODE,
                action: PaletteAction::SqlExport(ExportFormat::Json),
            });
            items.push(PaletteItem {
                id: "action:save-query".into(),
                group: PaletteGroup::Actions,
                label: text(tkey!("shell.palette.save_query.label")),
                detail: Some(tab_title.clone()),
                keywords: words(tkey!("shell.palette.save_query.keywords")),
                shortcut: Some(vec![mod_.clone(), "S".into()]),
                icon: &icons::CHECK,
                action: PaletteAction::SaveQuery,
            });
            items.push(PaletteItem {
                id: "action:rename-query-tab".into(),
                group: PaletteGroup::Actions,
                label: text(tkey!("shell.palette.rename_tab.label")),
                detail: Some(tab_title),
                keywords: words(tkey!("shell.palette.rename_tab.keywords")),
                shortcut: None,
                icon: &icons::EDIT,
                action: PaletteAction::RenameQueryTab,
            });
        }

        if let Some(current) = current_palette_table(s) {
            let qualified = format!("{}.{}", current.0.schema, current.0.name);
            items.push(PaletteItem {
                id: "action:current-data".into(),
                group: PaletteGroup::Actions,
                label: fill(
                    tkey!("shell.palette.current_data.label"),
                    &[("table", &qualified)],
                ),
                detail: Some(text(tkey!("shell.palette.current_data.detail"))),
                keywords: keywords_in(
                    locale,
                    tkey!("shell.palette.current_data.keywords"),
                    &[("table", &qualified)],
                ),
                shortcut: None,
                icon: &crate::tokens::TABLE,
                action: PaletteAction::OpenTable {
                    table: current.0.clone(),
                    kind: DocumentTabKind::Data,
                    estimated_rows: current.1,
                },
            });
            items.push(PaletteItem {
                id: "action:current-structure".into(),
                group: PaletteGroup::Actions,
                label: fill(
                    tkey!("shell.palette.current_structure.label"),
                    &[("table", &qualified)],
                ),
                detail: Some(text(tkey!("shell.palette.current_structure.detail"))),
                keywords: keywords_in(
                    locale,
                    tkey!("shell.palette.current_structure.keywords"),
                    &[("table", &qualified)],
                ),
                shortcut: None,
                icon: &icons::CODE_LINES,
                action: PaletteAction::OpenTable {
                    table: current.0,
                    kind: DocumentTabKind::Structure,
                    estimated_rows: current.1,
                },
            });
        }
    }

    items.push(PaletteItem {
        id: "action:saved-queries".into(),
        group: PaletteGroup::Actions,
        label: text(tkey!("shell.palette.saved_queries.label")),
        detail: None,
        keywords: words(tkey!("shell.palette.saved_queries.keywords")),
        shortcut: None,
        icon: &icons::BULLET_LIST,
        action: PaletteAction::SavedQueries,
    });

    items.push(PaletteItem {
        id: "action:settings".into(),
        group: PaletteGroup::Actions,
        label: text(tkey!("shell.palette.settings.label")),
        detail: Some(text(tkey!("shell.palette.settings.detail"))),
        keywords: words(tkey!("shell.palette.settings.keywords")),
        shortcut: None,
        icon: &icons::SETTINGS_GEAR,
        action: PaletteAction::OpenSettings,
    });

    items.push(PaletteItem {
        id: "action:connections".into(),
        group: PaletteGroup::Actions,
        label: text(tkey!("shell.palette.connections.label")),
        detail: None,
        keywords: words(tkey!("shell.palette.connections.keywords")),
        shortcut: Some(vec![
            mod_.clone(),
            text(tkey!("common.key.shift")),
            "C".into(),
        ]),
        icon: &icons::SERVER,
        action: PaletteAction::OpenConnectionManager,
    });

    items.push(PaletteItem {
        id: "action:theme".into(),
        group: PaletteGroup::Actions,
        label: text(match s.prefs.theme {
            ThemeMode::System => tkey!("shell.palette.theme.label_system"),
            ThemeMode::Dark => tkey!("shell.palette.theme.label_dark"),
            ThemeMode::Light => tkey!("shell.palette.theme.label_light"),
        }),
        detail: Some(text(tkey!("shell.palette.theme.detail"))),
        keywords: words(tkey!("shell.palette.theme.keywords")),
        shortcut: None,
        icon: &icons::APPEARANCE,
        action: PaletteAction::ToggleTheme,
    });

    if let Some(session) = active {
        let selected_schema = s.explorer.selected_schema.clone();
        let system_schemas = system_schema_label(session.kind);
        items.push(PaletteItem {
            id: "action:refresh".into(),
            group: PaletteGroup::Actions,
            label: text(tkey!("shell.palette.refresh.label")),
            detail: selected_schema.clone(),
            keywords: words(tkey!("shell.palette.refresh.keywords")),
            shortcut: Some(vec!["F5".into()]),
            icon: &icons::REFRESH,
            action: PaletteAction::RefreshSchema,
        });
        items.push(PaletteItem {
            id: "action:system-schemas".into(),
            group: PaletteGroup::Actions,
            label: if s.explorer.include_system {
                text(tkey!("shell.palette.system_schemas.hide"))
            } else {
                text(tkey!("shell.palette.system_schemas.show"))
            },
            detail: s
                .explorer
                .include_system
                .then(|| system_schemas.to_string()),
            keywords: keywords_in(
                locale,
                tkey!("shell.palette.system_schemas.keywords"),
                &[("schemas", &system_schemas)],
            ),
            shortcut: None,
            icon: &icons::DOT_GRID,
            action: PaletteAction::ToggleSystemSchemas,
        });
        items.push(PaletteItem {
            id: "action:disconnect".into(),
            group: PaletteGroup::Actions,
            label: fill(
                tkey!("shell.palette.disconnect.label"),
                &[("name", &session.profile_name)],
            ),
            detail: Some(text(tkey!("shell.palette.disconnect.detail"))),
            keywords: words(tkey!("shell.palette.disconnect.keywords")),
            shortcut: None,
            icon: &icons::CIRCLE_BAN_SIGN,
            action: PaletteAction::DisconnectActive,
        });
    }

    if let Some(session) = active
        && backup_supported(session.kind)
    {
        items.push(PaletteItem {
            id: "action:backup".into(),
            group: PaletteGroup::Actions,
            label: text(tkey!("shell.palette.backup.label")),
            detail: Some(session.server_info.database.clone()),
            keywords: words(tkey!("shell.palette.backup.keywords")),
            shortcut: None,
            icon: &icons::ARCHIVE,
            action: PaletteAction::OpenBackup(BackupDialogTab::Backup),
        });
        items.push(PaletteItem {
            id: "action:restore".into(),
            group: PaletteGroup::Actions,
            label: text(tkey!("shell.palette.restore.label")),
            detail: Some(session.server_info.database.clone()),
            keywords: words(tkey!("shell.palette.restore.keywords")),
            shortcut: None,
            icon: &icons::ARROW_UP,
            action: PaletteAction::OpenBackup(BackupDialogTab::Restore),
        });
    }

    let active_id = s.conn.active_session;
    for session in &s.conn.sessions {
        if Some(session.session_id) == active_id {
            continue;
        }
        items.push(PaletteItem {
            id: format!("switch:{}", session.session_id),
            group: PaletteGroup::Connections,
            label: fill(
                tkey!("shell.palette.switch.label"),
                &[("name", &session.profile_name)],
            ),
            detail: Some(format!(
                "{}@{}",
                session.server_info.user, session.server_info.database
            )),
            keywords: keywords_in(
                locale,
                tkey!("shell.palette.switch.keywords"),
                &[
                    ("name", &session.profile_name),
                    ("database", &session.server_info.database),
                ],
            ),
            shortcut: None,
            icon: db_kind_icon(session.kind),
            action: PaletteAction::SwitchSession(session.session_id),
        });
    }

    for profile in &s.conn.profiles {
        items.push(PaletteItem {
            id: format!("connect:{}", profile.id),
            group: PaletteGroup::Connections,
            label: fill(
                tkey!("shell.palette.connect.label"),
                &[("name", &profile.name)],
            ),
            detail: Some(format!(
                "{}@{}:{}/{}",
                profile.username, profile.host, profile.port, profile.database
            )),
            keywords: keywords_in(
                locale,
                tkey!("shell.palette.connect.keywords"),
                &[
                    ("name", &profile.name),
                    ("host", &profile.host),
                    ("database", &profile.database),
                    ("user", &profile.username),
                ],
            ),
            shortcut: None,
            icon: db_kind_icon(profile.kind),
            action: PaletteAction::ConnectProfile(profile.id),
        });
    }

    if active.is_some() {
        for query in s.saved_queries.list() {
            items.push(PaletteItem {
                id: format!("query:{}", query.id),
                group: PaletteGroup::Queries,
                label: fill(
                    tkey!("shell.palette.open_query.label"),
                    &[("name", &query.name)],
                ),
                detail: Some(db_kind_label(query.kind).to_string()),
                keywords: words(tkey!("shell.palette.open_query.keywords")),
                shortcut: None,
                icon: db_kind_icon(query.kind),
                action: PaletteAction::OpenSavedQuery(query.id),
            });
        }

        for table in s.explorer.tables.iter() {
            let qualified = table_key_of(table);
            let detail = table_kind_label_in(locale, table.kind).to_string();
            let kind = format!("{:?}", table.kind);
            items.push(PaletteItem {
                id: format!("data:{qualified}"),
                group: PaletteGroup::Tables,
                label: fill(
                    tkey!("shell.palette.open_data.label"),
                    &[("table", &qualified)],
                ),
                detail: Some(detail.clone()),
                keywords: keywords_in(
                    locale,
                    tkey!("shell.palette.open_data.keywords"),
                    &[("table", &qualified), ("kind", &kind)],
                ),
                shortcut: None,
                icon: table_kind_icon(table.kind),
                action: PaletteAction::OpenTable {
                    table: TableRef {
                        schema: table.schema.clone(),
                        name: table.name.clone(),
                    },
                    kind: DocumentTabKind::Data,
                    estimated_rows: table.estimated_rows,
                },
            });
            items.push(PaletteItem {
                id: format!("structure:{qualified}"),
                group: PaletteGroup::Tables,
                label: fill(
                    tkey!("shell.palette.open_structure.label"),
                    &[("table", &qualified)],
                ),
                detail: Some(detail),
                keywords: keywords_in(
                    locale,
                    tkey!("shell.palette.open_structure.keywords"),
                    &[("table", &qualified), ("kind", &kind)],
                ),
                shortcut: None,
                icon: &icons::CODE_LINES,
                action: PaletteAction::OpenTable {
                    table: TableRef {
                        schema: table.schema.clone(),
                        name: table.name.clone(),
                    },
                    kind: DocumentTabKind::Structure,
                    estimated_rows: table.estimated_rows,
                },
            });
        }
    }

    items
}

/// The table targeted by the "current table" actions: the active table tab,
/// otherwise the table selected in the explorer.
fn current_palette_table(s: &AppState) -> Option<(TableRef, Option<i64>)> {
    if let Some(session) = s.conn.active_session
        && let Some(tab) = s.tabs.active_tab(session)
        && let Some(table) = &tab.table
    {
        let estimated = s
            .explorer
            .tables
            .iter()
            .find(|entry| entry.schema == table.schema && entry.name == table.name)
            .and_then(|entry| entry.estimated_rows)
            .or(tab.row_count);
        return Some((table.clone(), estimated));
    }
    s.explorer.selected_table_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_score_matches_substrings_and_subsequences() {
        assert_eq!(fuzzy_score("Open data: public.users", ""), Some(1));
        assert_eq!(fuzzy_score("Open data", "data"), Some(100 - 5));
        assert!(fuzzy_score("Open data", "opdt").is_some());
        assert_eq!(fuzzy_score("Open data", "zzz"), None);
    }

    fn item(id: &str, group: PaletteGroup, label: &str) -> PaletteItem {
        PaletteItem {
            id: id.into(),
            group,
            label: label.into(),
            detail: None,
            keywords: String::new(),
            shortcut: None,
            icon: &icons::PLUS,
            action: PaletteAction::OpenSettings,
        }
    }

    #[test]
    fn filter_orders_groups_and_scores() {
        let items = vec![
            item("t1", PaletteGroup::Tables, "Open data: public.users"),
            item("a1", PaletteGroup::Actions, "New SQL tab"),
            item("c1", PaletteGroup::Connections, "Connect to local"),
        ];
        // Empty query keeps group order Actions, Connections, Tables.
        let order = filter_items(&items, "");
        let ids: Vec<&str> = order.iter().map(|&i| items[i].id.as_str()).collect();
        assert_eq!(ids, vec!["a1", "c1", "t1"]);
        // Non-empty query: best substring match first.
        let order = filter_items(&items, "users");
        assert_eq!(items[order[0]].id, "t1");
    }

    #[test]
    fn german_items_are_found_by_german_and_english_words() {
        let s = crate::test_support::demo_state();
        let items = build_items_in(&s, crate::i18n::DE);
        for query in ["settings", "einstellungen"] {
            let order = filter_items(&items, query);
            assert_eq!(items[order[0]].id, "action:settings", "{query}");
            assert_eq!(items[order[0]].label, "Einstellungen öffnen");
        }
    }

    #[test]
    fn backup_actions_and_system_schema_text_follow_the_session_kind() {
        let mut s = crate::test_support::demo_state();
        let pg_items = build_items(&s);
        assert!(
            pg_items
                .iter()
                .any(|item| matches!(item.action, PaletteAction::OpenBackup(_)))
        );
        let pg_toggle = pg_items
            .iter()
            .find(|item| item.action == PaletteAction::ToggleSystemSchemas)
            .unwrap();
        assert!(pg_toggle.keywords.contains("pg_catalog"));

        let session_id = crate::test_support::demo_session_id();
        for session in &mut s.conn.sessions {
            if session.session_id == session_id {
                session.kind = db_core::DbKind::MySql;
                session.server_info.kind = db_core::DbKind::MySql;
            }
        }
        let mysql_items = build_items(&s);
        assert!(
            !mysql_items
                .iter()
                .any(|item| matches!(item.action, PaletteAction::OpenBackup(_)))
        );
        let mysql_toggle = mysql_items
            .iter()
            .find(|item| item.action == PaletteAction::ToggleSystemSchemas)
            .unwrap();
        assert!(mysql_toggle.keywords.contains("performance_schema"));
        assert!(!mysql_toggle.keywords.contains("pg_catalog"));
    }
}
