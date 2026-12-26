//! Only display the current connection. Do not show saved endpoint details,
//! provider credentials, executable paths or a stale list while disconnected.

use rune::{El, col, el, row, text};

use crate::api::dto::CapabilityKind;
use crate::app::{Command, ConnPhase};
use crate::ui::{Root, adapter, motion, tokens, widgets};

use super::{actions, hint, ready, section};

/// A reconnect or a resync retires both the pending indicator and any error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) struct ServiceCheck(u64, u64, u64);

impl ServiceCheck {
    pub(in crate::ui) fn current(root: &Root) -> Self {
        let conn = &root.app.conn;
        Self(
            conn.daemon_generation,
            conn.stream_generation,
            conn.resync_generation,
        )
    }
}

pub(super) fn view(root: &Root) -> El {
    let conn = &root.app.conn;
    let t = tokens::tokens();
    let mut block = col().key("settings-service").w_full().gap(tokens::S3);
    let mut header = actions()
        .w_full()
        .child(section("本机服务"))
        .child(el().grow(1.0));
    if !ready(root) {
        let (reason, retry) = if conn.resync_pending.is_some() {
            (
                "正在同步对话和任务…",
                conn.resync_retry_at_ms != 0 && !conn.resync_in_flight,
            )
        } else {
            match conn.phase {
                ConnPhase::Connecting => ("正在连接…", false),
                ConnPhase::Unauthorized => ("连接授权已失效，请重新连接。", true),
                _ => (
                    conn.last_error.map_or(
                        "无法连接到负责保存对话和运行任务的本机服务。",
                        |e| e.message(),
                    ),
                    true,
                ),
            }
        };
        if retry {
            header = header.child(
                widgets::button("重新连接", widgets::Tone::Secondary, |root| {
                    if !ready(root) {
                        adapter::dispatch(root, Command::Connect);
                    }
                })
                .key("settings-reconnect"),
            );
        }
        return block.child(header).child(hint(reason).role("status"));
    }

    let check = Some(ServiceCheck::current(root));
    let busy = root.ui.settings.service_check == check;
    let failed = root.ui.settings.service_failed == check;
    let refresh = widgets::button(
        if busy { "正在刷新…" } else { "刷新" },
        widgets::Tone::Secondary,
        |root| {
            if ready(root) {
                adapter::dispatch(root, Command::RefreshCapabilities);
            }
        },
    )
    .key("settings-refresh-service")
    .label("刷新本机服务状态")
    .disabled(busy)
    .focusable(!busy);
    block = block.child(header.child(refresh));
    if failed {
        return block.child(
            hint("未能获取最新状态，请稍后重试。")
                .role("alert")
                .color(t.warn),
        );
    }
    if let Some(health) = &root.app.health {
        let summary = format!(
            "已连接  ·  openo1d {}  ·  API {}",
            health.daemon_version, health.api_version
        );
        block = block.child(
            hint(&summary)
                .key("settings-service-status")
                .font(tokens::tabular(tokens::caption()))
                .role("status"),
        );
    }
    let Some(snapshot) = &root.app.capabilities else {
        return block;
    };
    let capabilities = &snapshot.capabilities;
    if capabilities.is_empty() {
        return block.child(hint("服务未报告任何工具。"));
    }
    let open = root.ui.settings.capabilities_open;
    let count = capabilities.iter().filter(|c| c.available).count();
    block = block.child(
        actions()
            .w_full()
            .child(
                hint(&format!("{count} / {} 组工具就绪", capabilities.len()))
                    .font(tokens::tabular(tokens::caption()))
                    .grow(1.0),
            )
            .child(
                widgets::button(
                    if open { "收起工具" } else { "查看工具" },
                    widgets::Tone::Ghost,
                    |root| {
                        root.ui.settings.capabilities_open = !root.ui.settings.capabilities_open;
                    },
                )
                .key("settings-capabilities")
                .expanded(open),
            ),
    );
    if open {
        let mut list = col()
            .key("settings-capability-list")
            .w_full()
            .gap(tokens::S2);
        for item in capabilities {
            let label = match item.kind {
                Some(CapabilityKind::Workspace) => "工作区文件",
                Some(CapabilityKind::Shell) => "终端",
                Some(CapabilityKind::Web) => "搜索与网页读取",
                Some(CapabilityKind::Browser) => "浏览器",
                Some(CapabilityKind::ComputerUse) => "桌面控制",
                Some(CapabilityKind::Math) => "数学计算",
                None => item.id.as_str(),
            };
            let (status, color) = if item.available {
                ("就绪", t.accent_text)
            } else {
                ("不可用", t.warn)
            };
            list = list.child(
                row()
                    .key(format!("settings-capability-{}", item.id))
                    .w_full()
                    .items_center()
                    .gap(tokens::S2)
                    .child(
                        text(label)
                            .font(tokens::body())
                            .color(t.text)
                            .min_w(0.0)
                            .grow(1.0)
                            .wrap_anywhere(),
                    )
                    .child(hint(status).color(color)),
            );
        }
        block = block.child(motion::accordion_body(list.child(hint(
            "工具是否就绪由本机服务报告。实际使用仍受项目权限和审批限制。",
        ))));
    }
    block
}
