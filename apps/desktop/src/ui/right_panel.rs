//! The same inspector is used docked and in the narrow-window drawer.

use crate::app::{Command, RightTab};
use crate::ui::{Root, adapter, icons, kit, motion, shell, tokens, widgets, workdesk};
use rune::{Color, El, col, el, row, text};

mod approvals;
mod changes;
pub(super) mod detail;
pub(super) mod injection;
mod progress;
pub(super) use progress::role_label;
mod receipts;
mod review;

fn scroll(key: &str) -> El {
    col()
        .key(key)
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .padding(18.0)
        .gap(14.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
}

fn activate(root: &mut Root, tab: RightTab) {
    if tab != RightTab::Editor {
        crate::ui::editor::stop_preview(root);
    }
    root.ui.shell.navigation_id = root.ui.shell.navigation_id.wrapping_add(1);
    root.app.nav.right_tab = tab;
    if !workdesk::online(root) {
        return;
    }
    match tab {
        RightTab::Diff
            if root.app.works.diff.is_none()
                && !root.app.works.diff_loading
                && root.app.works.diff_error.is_none() =>
        {
            if let Some(work_id) = root.app.works.selected.clone() {
                adapter::dispatch(root, Command::LoadDiff { work_id });
            }
        }
        RightTab::Approvals
            if !root.app.approval_queue_ready() && !root.app.approval_list_in_flight =>
        {
            adapter::dispatch(root, Command::LoadApprovals);
        }
        _ => {}
    }
}

fn tab_button(
    root: &Root,
    tab: RightTab,
    key: &str,
    label: &str,
    count: usize,
    compact: bool,
) -> El {
    let t = tokens::tokens();
    let selected = root.app.nav.right_tab == tab;
    let glyph = match tab {
        RightTab::Work => "layers",
        RightTab::Diff => "changes",
        RightTab::Approvals => "verify",
        RightTab::Editor => "pencil",
    };
    let mut button = row()
        .key(key)
        .role("tab")
        .checked(selected)
        .focusable(true)
        .label(format!("{label} {count}"))
        .h(32.0)
        .px(if compact { 4.0 } else { 7.0 })
        .gap(4.0)
        .items_center()
        .radius(8.0)
        .fill(if selected {
            t.bg.mix(t.accent, 0.085)
        } else {
            Color::TRANSPARENT
        })
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(icons::icon(glyph, 16.0, if selected { t.accent_text } else { t.text_tertiary }))
        .child(text(label).font(tokens::body()).color(if selected {
            t.accent_text
        } else {
            t.text_secondary
        }));
    if count > 0 && (!compact || tab == RightTab::Approvals) {
        button = button.child(kit::rolling_number(
            kit::neutral_kit(),
            &format!("count-{key}"),
            count as f64,
            tokens::tabular(tokens::mono()),
            if tab == RightTab::Approvals {
                t.warn
            } else {
                t.text_tertiary
            },
        ));
    }
    button.on_press(move |root: &mut Root| activate(root, tab))
}

pub fn view(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let compact = width < 444.0;
    let changes = root
        .app
        .works
        .diff
        .as_ref()
        .filter(|diff| root.app.works.selected.as_ref() == Some(&diff.work_id))
        .map_or(0, |diff| diff.files.len());
    let tabs = row()
        .key("right-tabs")
        .role("tablist")
        .label("工作面板")
        .min_w(0.0)
        .grow(1.0)
        .items_center()
        .gap(4.0)
        .child(tab_button(
            root,
            RightTab::Work,
            "right-work",
            "任务",
            root.app.visible_works().len(),
            compact,
        ))
        .child(tab_button(
            root,
            RightTab::Diff,
            "right-diff",
            "更改",
            changes,
            compact,
        ))
        .child(tab_button(
            root,
            RightTab::Approvals,
            "right-approvals",
            "审批",
            root.app.visible_approvals().len(),
            compact,
        ))
        .child(tab_button(
            root, RightTab::Editor, "right-editor", "工作区", root.ui.editor.tab_count(), compact,
        ));
    let header = row()
        .key("right-header")
        .w_full()
        .h(tokens::PANEL_HEADER_H)
        .items_center()
        .px(10.0)
        .child(tabs)
        .child(icons::button("x", "关闭工作面板", shell::toggle_right).key("drawer-close"));
    let content = match root.app.nav.right_tab {
        RightTab::Work => work_tab(root, width),
        RightTab::Diff => changes::view(root),
        RightTab::Approvals => approvals::view(root),
        RightTab::Editor => crate::ui::editor::panel(root, width - 1.0),
    };
    row()
        .key("right")
        .w(width)
        .h_full()
        .min_w(0.0)
        .child(el().w(1.0).h_full().fill(t.separator))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .fill(t.card)
                .child(header)
                .child(widgets::divider())
                .child(motion::accordion_body(content)),
        )
}

fn work_tab(root: &Root, width: f32) -> El {
    let app = &root.app;
    let selection = app.works.selection_generation();
    if root.ui.workspace.list_for != Some(selection)
        && let Some(work) = app.selected_work()
    {
        return detail::view(root, work, width);
    }
    let mut bar = row()
        .key("work-scope-bar")
        .w_full()
        .gap(6.0)
        .items_center()
        .flex_wrap()
        .child(workdesk::scope(root))
        .child(el().grow(1.0))
        .child(
            icons::button("refresh-cw", "刷新任务列表", workdesk::reload)
                .disabled(!workdesk::online(root) || app.works.loading),
        );
    if root.app.nav.screen != crate::app::Screen::Work {
        bar = bar.child(widgets::button_tx("新建任务", widgets::Tone::Secondary, shell::new_work)
            .key("new-work-toggle"));
    }
    let mut list = scroll("work-tab").child(bar);
    if app.works.selected.is_some() && app.selected_work().is_none() {
        if app.works.detail_loading {
            list = list.child(motion::status_text(widgets::caption("正在加载任务详情…")));
        } else if let Some(limit) = app.works.detail_too_large {
            let selected = app.works.selected.clone();
            list = list.child(widgets::banner(
                &format!("所选任务详情超过 {} MiB，已保留选择和草稿。重新读取前无法操作此任务。", limit / (1024 * 1024)),
                widgets::Tone::Danger,
            )).child(widgets::button("重新读取任务详情", widgets::Tone::Secondary, move |root| {
                if root.app.works.selection_generation() == selection
                    && let Some(id) = selected.as_deref()
                    && root.app.works.selected.as_deref() == Some(id)
                {
                    adapter::dispatch(root, Command::LoadWork { work_id: id.to_owned() });
                }
            }).disabled(!workdesk::online(root)));
        } else if app.works.detail_failed {
            list = list.child(widgets::banner(
                "任务详情加载失败，请重新选择任务。",
                widgets::Tone::Danger,
            ));
        }
    }
    list.child(workdesk::tasks(root, false))
}
