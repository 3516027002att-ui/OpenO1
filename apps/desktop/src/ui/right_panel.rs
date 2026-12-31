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
        RightTab::Work => {
            if root.app.works.list.is_empty() {
                workdesk::reload(root);
            }
            workdesk::sync_panel_selection(root);
        }
        _ => {}
    }
}

fn tab_button(
    root: &Root,
    tab: RightTab,
    key: &str,
    label: &str,
    count: Option<usize>,
    width: f32,
) -> El {
    let t = tokens::tokens();
    let selected = root.app.nav.right_tab == tab;
    let compact = width < 540.0;
    let icons_only = width < 416.0;
    let glyph = match tab {
        RightTab::Work => "layers",
        RightTab::Diff => "changes",
        RightTab::Approvals => "verify",
        RightTab::Editor => "pencil",
        RightTab::Canvas => "canvas",
    };
    let aria_label = match count {
        Some(n) => format!("{label} {n}"),
        None => label.to_owned(),
    };
    let mut button = row()
        .key(key)
        .role("tab")
        .checked(selected)
        .focusable(true)
        .label(&aria_label)
        .help(aria_label)
        .h(32.0)
        .px(if compact && !icons_only { 3.0 } else { 6.0 })
        .gap(if compact { 3.0 } else { 4.0 })
        .items_center()
        .radius(tokens::RADIUS_SM)
        .fill(if selected {
            t.bg.mix(t.accent, 0.085)
        } else {
            Color::TRANSPARENT
        })
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .motion(motion::indicator())
        .child(icons::icon(glyph, 16.0, if selected { t.accent_text } else { t.text_tertiary }));
    if selected || !icons_only {
        button = button.child(text(label).font(tokens::body()).color(if selected {
            t.accent_text
        } else {
            t.text_secondary
        }));
    }
    if let Some(count) = count
        && count > 0
        && (!compact || tab == RightTab::Approvals)
    {
        let color = if tab == RightTab::Approvals { t.warn } else { t.text_tertiary };
        let style = tokens::tabular(tokens::caption());
        button = button.child(if count > 99 {
            text("99+").font(style).color(color)
        } else {
            kit::rolling_number(kit::neutral_kit(), &format!("count-{key}"), count as f64, style, color)
        });
    }
    button.on_press(move |root: &mut Root| activate(root, tab))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    Docked,
    Swapped,
    Drawer,
    Focused,
}

pub(super) fn view(root: &Root, width: f32, height: f32, placement: Placement) -> El {
    let t = tokens::tokens();
    let swapped = placement == Placement::Swapped;
    let drawer = matches!(placement, Placement::Drawer | Placement::Focused);
    let panel_works = (root.app.nav.right_tab == RightTab::Work)
        .then(|| workdesk::visible_panel_works(root));
    let work_count = panel_works
        .as_ref()
        .map_or_else(|| workdesk::visible_panel_work_count(root), Vec::len);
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
        .clip_x()
        .items_center()
        .gap(if width < 540.0 { 2.0 } else { 4.0 })
        .child(tab_button(
            root,
            RightTab::Work,
            "right-work",
            "任务",
            Some(work_count),
            width,
        ))
        .child(tab_button(
            root,
            RightTab::Diff,
            "right-diff",
            "更改",
            Some(changes),
            width,
        ))
        .child(tab_button(
            root,
            RightTab::Approvals,
            "right-approvals",
            "审批",
            Some(root.app.visible_approvals().len()),
            width,
        ))
        .child(tab_button(
            root, RightTab::Editor, "right-editor", "工作区", None, width,
        ))
        .child(tab_button(
            root, RightTab::Canvas, "right-canvas", "画布", Some(root.app.openui.canvas_count()), width,
        ));
    let header = row()
        .key("right-header")
        .w_full()
        .h(tokens::PANEL_HEADER_H)
        .items_center()
        .px(8.0)
        .gap(2.0)
        .child(tabs)
        .child(
            if placement == Placement::Focused {
                widgets::button("返回正文", widgets::Tone::Secondary, shell::toggle_right)
                    .help("返回正文   Esc")
            } else {
                icons::button("x", "关闭工作面板", shell::toggle_right)
            }
            .key("drawer-close"),
        );
    let content = match root.app.nav.right_tab {
        RightTab::Work => work_tab(
            root,
            panel_works.as_deref().unwrap_or(&[]),
            width,
            (height - tokens::PANEL_HEADER_H).max(0.0),
        ),
        RightTab::Diff => changes::view(root),
        RightTab::Approvals => approvals::view(root),
        RightTab::Editor => crate::ui::editor::panel(root, width - 1.0, placement == Placement::Focused),
        RightTab::Canvas => crate::ui::openui::canvas::panel(root, width - 1.0),
    };
    let body = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(t.card)
        .child(header)
        .child(widgets::divider())
        .child(motion::accordion_body(content));
    let mut panel = row().key("right").w(width).h_full().min_w(0.0);
    if swapped && !drawer {
        panel = panel
            .child(body)
            .child(el().w(1.0).h_full().fill(t.separator));
    } else {
        panel = panel
            .child(el().w(1.0).h_full().fill(t.separator))
            .child(body);
    }
    panel
}

fn panel_work_row(root: &Root, work: &crate::api::dto::WorkRecord) -> El {
    let t = tokens::tokens();
    let generation = root.app.works.selection_generation();
    let id = work.id.clone();
    let display = workdesk::display_status(root, work);
    let status = workdesk::status_label(display, work);
    let title = if work.title.trim().is_empty() {
        work.prompt
            .lines()
            .next()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("未命名任务")
    } else {
        work.title.as_str()
    };
    let selected = root.app.works.selected.as_deref() == Some(id.as_str())
        && (workdesk::in_conversation(root)
            || root.ui.workspace.list_for != Some(generation));
    let phase = workdesk::phase_label(&work.phase);
    let mut meta = vec![workdesk::tier_name(work.execution_tier).to_owned()];
    if matches!(
        display,
        crate::api::dto::WorkStatus::Queued
            | crate::api::dto::WorkStatus::Running
            | crate::api::dto::WorkStatus::WaitingApproval
    ) && !phase.is_empty()
        && phase != status
        && !phase.contains('_')
    {
        meta.push(phase.to_owned());
    }
    let subtitle = meta.join(" · ");
    row()
        .key(format!("panel-work-row-{id}"))
        .role("button")
        .label(format!("{title} · {status}"))
        .focusable(true)
        .w_full()
        .min_w(0.0)
        .min_h(44.0)
        .px(tokens::S2)
        .py(tokens::S2)
        .gap(8.0)
        .items_center()
        .radius(tokens::RADIUS_MD)
        .fill(if selected {
            t.bg.mix(t.accent, 0.085)
        } else {
            Color::TRANSPARENT
        })
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(
            "work",
            14.0,
            if selected {
                t.accent_text
            } else {
                t.text_secondary
            },
        ))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title)
                        .font(tokens::body())
                        .color(if selected { t.accent_text } else { t.text })
                        .truncate_middle_with(rune::MiddleTruncate::tail(4))
                        .help_when_truncated(title.to_owned()),
                )
                .child(widgets::caption(&subtitle).truncate()),
        )
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(workdesk::status_color(display)),
        )
        .child(motion::status_text(
            text(status)
                .key(format!("panel-work-status-{id}-{display:?}"))
                .font(tokens::caption())
                .color(workdesk::status_color(display)),
        ))
        .on_press(move |root: &mut Root| {
            if generation == root.app.works.selection_generation()
                && root
                    .app
                    .visible_works()
                    .iter()
                    .any(|w| w.id == id && root.app.work_in_scope(w))
            {
                root.ui.workspace.list_for = None;
                root.ui.workspace.close_menu();
                if workdesk::in_conversation(root) {
                    shell::open_work(root, &id);
                } else {
                    shell::open_work_in_panel(root, &id);
                }
            }
        })
}

fn work_group(
    mut list: El,
    root: &Root,
    key: &str,
    label: &str,
    color: Color,
    items: &[&crate::api::dto::WorkRecord],
) -> El {
    if items.is_empty() {
        return list;
    }
    let header = row()
        .key(format!("work-group-{key}"))
        .w_full()
        .pt(6.0)
        .pb(2.0)
        .px(4.0)
        .gap(6.0)
        .items_center()
        .child(el().size(6.0, 6.0).radius(3.0).fill(color))
        .child(widgets::caption(label).color(tokens::tokens().text_secondary))
        .child(widgets::caption(&items.len().to_string()).font(tokens::tabular(tokens::caption())));
    list = list.child(header);
    for work in items {
        list = list.child(panel_work_row(root, work));
    }
    list
}

fn work_tab(
    root: &Root,
    works: &[&crate::api::dto::WorkRecord],
    width: f32,
    height: f32,
) -> El {
    let app = &root.app;
    let selection = app.works.selection_generation();
    let in_main_stage = workdesk::in_conversation(root);
    if !in_main_stage && root.ui.workspace.list_for != Some(selection) {
        if let Some(work) = app.selected_work() {
            let show_back = works.len() > 1
                || app.works.next_after_id.is_some()
                || works.first().is_some_and(|first| first.id != work.id);
            return workdesk::conversation::panel_view(root, width, height, show_back);
        }
        if works.len() == 1
            && workdesk::online(root)
            && app.works.next_after_id.is_none()
            && app.works.detail_too_large.is_none()
            && !app.works.detail_failed
            && app.works.detail_loading
            && app.works.selected.as_ref() == Some(&works[0].id)
        {
            return col()
                .key("work-tab-opening")
                .w_full()
                .grow(1.0)
                .center()
                .child(motion::status_text(widgets::caption("正在打开任务对话…")));
        }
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
    let mut list = scroll("work-tab").gap(6.0).child(bar);
    if app.works.selected.is_some() && app.selected_work().is_none() {
        if app.works.detail_loading {
            list = list.child(motion::status_text(widgets::caption("正在加载任务…")));
        } else if let Some(limit) = app.works.detail_too_large {
            let selected = app.works.selected.clone();
            list = list.child(widgets::banner(
                &format!("所选任务超过 {} MiB，已保留选择和草稿。重新读取前无法操作此任务。", limit / (1024 * 1024)),
                widgets::Tone::Danger,
            )).child(widgets::button("重新读取任务", widgets::Tone::Secondary, move |root| {
                if root.app.works.selection_generation() == selection
                    && let Some(id) = selected.as_deref()
                    && root.app.works.selected.as_deref() == Some(id)
                {
                    adapter::dispatch(root, Command::LoadWork { work_id: id.to_owned() });
                }
            }).disabled(!workdesk::online(root)));
        } else if app.works.detail_failed {
            list = list.child(widgets::banner(
                "任务加载失败，请重新选择任务。",
                widgets::Tone::Danger,
            ));
        }
    }
    if !workdesk::online(root) {
        list = list.child(workdesk::connection(root));
    } else if app.works.loading {
        list = list.child(motion::status_text(
            widgets::caption("正在同步任务…").key("work-loading"),
        ));
    } else if let Some(error) = &app.works.error {
        list = list.child(motion::failure_feedback(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    widgets::caption(error)
                        .min_w(0.0)
                        .grow(1.0)
                        .wrap_anywhere()
                        .color(tokens::tokens().error),
                )
                .child(widgets::button("重试", widgets::Tone::Secondary, workdesk::reload)),
        ));
    } else if works.is_empty() && app.works.next_after_id.is_none() {
        let label = if app.work_chat_filter().is_some() {
            "这段会话还没有后台任务"
        } else if app.nav.work_project().is_some() {
            "这个项目还没有后台任务"
        } else {
            "还没有后台任务"
        };
        return list.child(
            row()
                .w_full()
                .py(12.0)
                .gap(10.0)
                .items_center()
                .child(icons::icon("layers", 18.0, tokens::tokens().text_tertiary))
                .child(widgets::caption(label).wrap()),
        );
    }
    if app.works.list_reduced && app.works.error.is_none() && app.works.next_after_id.is_none() {
        list =
            list.child(widgets::caption("本次读取的任务较少，可切换项目或会话查找任务。").wrap());
    }
    let t = tokens::tokens();
    let mut running = Vec::new();
    let mut completed = Vec::new();
    let mut other = Vec::new();
    for work in works {
        match workdesk::display_status(root, work) {
            crate::api::dto::WorkStatus::Queued
            | crate::api::dto::WorkStatus::Running
            | crate::api::dto::WorkStatus::WaitingApproval => running.push(*work),
            crate::api::dto::WorkStatus::Completed => completed.push(*work),
            _ => other.push(*work),
        }
    }
    list = work_group(list, root, "running", "运行中", t.accent_text, &running);
    list = work_group(list, root, "completed", "已完成", t.success, &completed);
    list = work_group(list, root, "other", "已暂停 / 未完成", t.text_tertiary, &other);
    if app.works.next_after_id.is_some() {
        let busy = app.works.loading;
        list = list.child(
            widgets::button(
                if busy { "正在加载…" } else { "加载更多任务" },
                widgets::Tone::Ghost,
                adapter::more_works,
            )
            .key("work-panel-more")
            .disabled(busy || !workdesk::online(root)),
        );
    }
    list
}
