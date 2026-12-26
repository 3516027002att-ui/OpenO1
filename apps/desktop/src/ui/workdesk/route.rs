//! Only the selected Boost row opens this second level. A route remains
//! draft-local even if the user changes project, edits settings, or retries.
use super::{BoostRoute, Menu, PROMPT, Root, Tier, model, online};
use crate::ui::{icons, motion, picker, tokens};
use rune::{El, Tx, row, text};

pub(super) const FULL_WIDTH: f32 = 404.0;

pub(super) fn available(root: &Root) -> bool {
    super::launch(root).tier == Tier::Boost
        && online(root)
        && root.app.health.as_ref().is_some_and(|h| h.work_boost_route)
}

/// A draft retained across reconnects can always be returned to automatic
/// routing, even if this daemon no longer offers manual routes.
pub(super) fn can_open(root: &Root) -> bool {
    super::launch(root).tier == Tier::Boost
        && (available(root) || root.ui.workspace.boost_route.is_some())
}

pub(super) fn brief(route: BoostRoute) -> &'static str {
    match route {
        BoostRoute::Solo => "Solo",
        BoostRoute::Implementer => "实施",
        BoostRoute::Investigator => "调查",
        BoostRoute::MathProver => "数学证明",
    }
}

/// Reserve the additional tier label before deciding whether the model and
/// effort labels should collapse to their existing compact icon variants.
pub(super) fn extra_width(root: &Root, width: f32) -> f32 {
    match root.ui.workspace.boost_route {
        Some(_) if width >= FULL_WIDTH => 72.0,
        Some(BoostRoute::MathProver) => 20.0,
        _ => 0.0,
    }
}

pub(super) fn entry_id(route: Option<BoostRoute>) -> &'static str {
    match route {
        None => "work-route-auto",
        Some(BoostRoute::Solo) => "work-route-solo",
        Some(BoostRoute::Implementer) => "work-route-implementer",
        Some(BoostRoute::Investigator) => "work-route-investigator",
        Some(BoostRoute::MathProver) => "work-route-math-prover",
    }
}

pub(super) fn options(root: &Root, mut list: El) -> El {
    let t = tokens::tokens();
    let back = row()
        .key("work-route-back")
        .role("menuitem")
        .label("返回执行档位")
        .focusable(true)
        .focus_highlight(t.text.alpha(0.07))
        .w_full()
        .h(32.0)
        .px(7.0)
        .gap(5.0)
        .items_center()
        .radius(tokens::RADIUS_SM)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon("chevron-left", 15.0, t.text_secondary))
        .child(
            text("Boost 处理方式")
                .font(tokens::caption())
                .color(t.text_secondary),
        )
        .on_press(|root: &mut Root, tx: &mut Tx| {
            root.ui.workspace.menu = Some(Menu::Tier);
            tx.focus("work-tier-boost", false);
        });
    list = list.child(motion::popover_item(back, 0));
    let routes = [
        None,
        Some(BoostRoute::Solo),
        Some(BoostRoute::Implementer),
        Some(BoostRoute::Investigator),
        Some(BoostRoute::MathProver),
    ];
    let manual = available(root);
    for (index, route) in routes.into_iter().enumerate() {
        if !manual && route.is_some() {
            break;
        }
        let label = match route {
            None => "自动",
            Some(BoostRoute::Solo) => "直接处理 Solo",
            Some(role) => brief(role),
        };
        list = list.child(picker::entry(
            entry_id(route).into(),
            label,
            index + 1,
            Some(root.ui.workspace.boost_route == route),
            move |root, tx| {
                if root.ui.workspace.menu != Some(Menu::BoostRoute)
                    || super::launch(root).tier != Tier::Boost
                    || (route.is_some() && !available(root))
                {
                    return;
                }
                root.ui.workspace.boost_route = route;
                model::reconcile(root);
                root.ui.workspace.menu = None;
                tx.focus(PROMPT, false);
            },
        ));
    }
    list
}
