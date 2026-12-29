//! Read only the daemon's public receipts for the visible branch / selected
//! work. No command is reconstructed from a model's text or re-executed.
mod history;
use crate::app::RightTab;
use crate::app::work::{CommandEvent, is_shell};
use crate::ui::{Root, shell, tokens, widgets};
pub(super) use history::{History, poll};
use rune::{El, GrowthSpec, ScrollSpec, col, text};
use serde_json::Value;

const LOG: &str = "terminal-agent-commands";

fn event_view(event: &CommandEvent) -> El {
    let t = tokens::tokens();
    let (label, color) = match event.result {
        Some(outcome) => (
            format!(
                "{} · {} ms",
                if outcome.success { "完成" } else { "失败" },
                outcome.duration_ms
            ),
            if outcome.success { t.success } else { t.error },
        ),
        None => ("发起调用".to_owned(), t.accent_text),
    };
    let args = event
        .result
        .is_none()
        .then(|| serde_json::from_str::<Value>(&event.preview).ok())
        .flatten();
    let preview = args
        .as_ref()
        .and_then(|a| a.get("cmd").or_else(|| a.get("command")))
        .and_then(Value::as_str)
        .unwrap_or(&event.preview);
    let mut card = col()
        .w_full()
        .min_w(0.0)
        .padding(9.0)
        .radius(8.0)
        .gap(5.0)
        .fill(t.sidebar_bg)
        .child(
            widgets::caption(&format!(
                "{} · {} · {label}",
                crate::platform::time::format_local(event.ts_ms),
                event.name
            ))
            .color(color)
            .wrap_anywhere(),
        );
    if let Some(worker) = event.worker_id.as_deref().filter(|s| !s.is_empty()) {
        card = card.child(widgets::caption(worker).truncate_middle().help(worker));
    }
    if let Some(dir) = args
        .as_ref()
        .and_then(|a| a.get("workdir"))
        .and_then(Value::as_str)
    {
        card = card.child(widgets::caption(dir).wrap_anywhere().selectable(true));
    }
    card.child(
        text(if preview.is_empty() {
            "（无输出）"
        } else {
            preview
        })
        .font(tokens::mono())
        .color(t.text)
        .wrap_anywhere()
        .selectable(true),
    )
}

pub(super) fn work_view(root: &Root) -> El {
    let app = &root.app;
    let Some(id) = app.works.selected.as_ref() else {
        return rune::el();
    };
    let mut pane = col()
        .key("work-agent-commands-pane")
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .on_mount(|_: &mut Root, tx| tx.request_poll());
    pane = pane
        .child(widgets::divider())
        .child(
            text("命令记录")
                .font(tokens::section())
                .color(tokens::tokens().text),
        )
        .child(history::controls(root));
    let mut list = col()
        .key(LOG)
        .role("log")
        .label("Agent 命令记录")
        .w_full()
        .min_w(0.0)
        .max_h(220.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(ScrollSpec {
            stick_bottom: history::at_head(root),
        })
        .on_at_bottom_if(history::on_bottom);
    let mut found = false;
    for request in app
        .visible_approvals()
        .iter()
        .filter(|a| is_shell(&a.tool_name) && a.work_id.as_ref() == Some(id))
    {
        found = true;
        list = list.child(
            col()
                .key(format!("terminal-approval-{}", request.approval_id))
                .w_full()
                .gap(5.0)
                .child(widgets::caption(&request.summary).wrap_anywhere())
                .child(widgets::button(
                    "查看待审批命令",
                    widgets::Tone::Secondary,
                    |root| {
                        shell::show_panel(root, RightTab::Approvals);
                    },
                )),
        );
    }
    let selection = app.works.selection_generation();
    let (saved, count) = history::count(root);
    found |= !history::can_show_empty(root);
    if let Some(last) = count.checked_sub(1).and_then(|i| history::row_at(root, i)) {
        found = true;
        let last = last.seq;
        list = list.child(
            col()
                .key("terminal-work-events")
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .growth(GrowthSpec::default())
                .virtual_rows(
                    count,
                    75.0,
                    move |r: &Root, i| {
                        let seq = history::row_at(r, i).map_or(0, |row| row.seq);
                        format!("command-{selection}-{saved}-{seq}").into()
                    },
                    |r: &Root, i| history::row_at(r, i).map_or_else(rune::el, event_view),
                )
                .virtual_rows_version((selection, saved, last, count))
                .virtual_overscan(0.75, 0.5),
        );
    }
    if !found {
        list = list.child(widgets::caption("暂无命令记录。").wrap());
    }
    pane.child(crate::ui::annotations::selectable(
        list,
        "terminal:agent".into(),
        None,
    ))
}
