//! Opt-in handoff between successive desktop processes in one `rune dev` session.

use crate::app::{RightTab, Screen};
use crate::ui::Root;

// Only navigation and presentation choices. Never serialize Root, editor text,
// identities, DTOs, pending effects, approvals or credentials to Rune's temp file.
#[derive(serde::Serialize, serde::Deserialize)]
struct Layout {
    screen: Screen,
    sidebar_collapsed: bool,
    right_collapsed: bool,
    right_tab: RightTab,
    #[serde(default)]
    panel_swapped: bool,
}

pub fn save(root: &Root) -> Vec<u8> {
    serde_json::to_vec(&Layout {
        screen: root.app.nav.screen,
        sidebar_collapsed: root.app.prefs.sidebar_collapsed,
        right_collapsed: root.app.prefs.right_collapsed,
        right_tab: root.app.nav.right_tab,
        panel_swapped: root.app.prefs.display.panel_swapped,
    })
    .unwrap_or_default()
}

pub fn restore(root: &mut Root, bytes: Vec<u8>) {
    let Ok(layout) = serde_json::from_slice::<Layout>(&bytes) else {
        return;
    };
    root.app.nav.screen = layout.screen;
    root.app.prefs.sidebar_collapsed = layout.sidebar_collapsed;
    root.app.prefs.right_collapsed = layout.right_collapsed;
    root.app.nav.right_tab = layout.right_tab;
    root.app.prefs.display.panel_swapped = layout.panel_swapped;
}
