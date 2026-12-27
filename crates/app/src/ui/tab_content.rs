//! Content of the document tabs: Data grid, Structure inspector and the SQL
//! editor tab.

use rune::{Cx, El, col};
use rune_kit::Kit;

use crate::state::AppState;
use crate::tabs::{Tab, TabKind};

pub fn view(
    s: &AppState,
    tab: &Tab,
    k: &'static Kit,
    cx: &Cx<AppState>,
    layer: &mut Vec<El>,
) -> El {
    crate::ui::result_grid::cell_menu(s, &tab.id, k, layer);
    match tab.kind {
        TabKind::Data => crate::ui::data_tab::view(s, tab, k, layer),
        TabKind::Structure => crate::ui::structure_tab::view(s, tab, k),
        TabKind::Sql => crate::ui::sql_tab::view(s, tab, k, cx, layer),
        TabKind::Welcome => welcome_placeholder(),
    }
}

fn welcome_placeholder() -> El {
    // Never mounted in the tab content area (Welcome renders via its own view).
    col().key("tab-content").w_full().h_full()
}
