//! Work choices belong to the unsent task. A role binding is never edited here.
use super::{Menu, PROMPT, Root, Tier, WorkModelSelection, online};
use crate::api::dto::ModelProviderKind;
use crate::app::model_choice::{Choice, model_ids};
use crate::app::panels::PanelWrite;
use crate::ui::picker::{self, heading};
use crate::ui::{composer, shell, widgets};
use rune::{El, Tx};

pub(super) const MODEL: &str = "work-model";
pub(super) const EFFORT: &str = "work-effort";
const COMPACT_EFFORT_W: f32 = 28.0 + 4.0;
pub(super) const MIN_CONTROLS_W: f32 = picker::MODEL_MIN_W + COMPACT_EFFORT_W;
const OLD_SERVER: &str = "本机服务版本较旧。请更新服务，或改用角色设置。";

fn choice(root: &Root) -> Option<Choice<'_>> {
    let launch = super::launch(root);
    root.app.models.work_choice(
        launch.tier,
        launch.route,
        root.ui.workspace.model_override.as_ref(),
    )
}

fn supports_override(root: &Root) -> bool {
    root.app
        .health
        .as_ref()
        .is_some_and(|h| h.work_model_override)
}

fn mixed(root: &Root) -> bool {
    let launch = super::launch(root);
    launch.tier != Tier::Standard
        && root.ui.workspace.model_override.is_none()
        && launch.route != Some(super::BoostRoute::Solo)
        && root
            .app
            .models
            .providers
            .iter()
            .any(|p| p.enabled && p.kind == ModelProviderKind::Llm)
}

pub(super) fn issue(root: &Root) -> Option<&'static str> {
    let ui = &root.ui.workspace;
    let models = &root.app.models;
    if super::launch(root).route.is_some() && !super::route::available(root) {
        return Some("本机服务不支持手动选择 Boost 处理方式。请更新服务，或在档位菜单中改回自动。");
    }
    if root.app.panel_write_pending(&PanelWrite::Binding) {
        return Some("正在更新模型…");
    }
    if (ui.model_override.is_some() || ui.effort.is_some()) && !supports_override(root) {
        return Some(OLD_SERVER);
    }
    if models.loading || models.provider_write_pending {
        return None;
    }
    if (ui.model_override.is_some() || ui.effort.is_some()) && !models.providers_ready {
        return Some("无法确认所选模型。请在模型设置中刷新供应商。");
    }
    let Some(current) = choice(root) else {
        return if ui.model_override.is_some() {
            Some("所选模型已不可用，请重新选择或改用角色设置。")
        } else if ui.effort.is_some() {
            Some("角色设置已变更。请重新选择模型或沿用角色的思考强度。")
        } else {
            None
        };
    };
    let caps = current.capabilities();
    if caps.normalize(ui.effort) != ui.effort {
        return Some("当前接口不支持此前选择的思考强度，请重新选择。");
    }
    None
}

/// A deliberate switch reuses a compatible value. An external configuration
/// change instead leaves the original draft untouched and surfaces an issue.
pub(super) fn reconcile(root: &mut Root) {
    let Some(level) = root.ui.workspace.effort else {
        return;
    };
    root.ui.workspace.effort =
        choice(root).and_then(|item| item.capabilities().normalize(Some(level)));
}

pub(super) fn controls(root: &Root, bar: El, width: f32) -> El {
    let ui = &root.ui.workspace;
    let current = choice(root);
    let model = match current {
        Some(c) => c.id,
        None if ui.model_override.is_some() => "重新选择",
        None if mixed(root) => "按角色分配",
        None => "选择模型",
    };
    let show_effort =
        ui.effort.is_some() || current.is_none_or(|c| !c.capabilities().efforts.is_empty());
    let compact = width < 220.0;
    let effort_width = if !show_effort {
        0.0
    } else if compact {
        COMPACT_EFFORT_W
    } else {
        108.0
    };
    let max = (width - effort_width).clamp(picker::MODEL_MIN_W, 192.0);
    let help = match current {
        Some(c) => format!(
            "{} · {} · {model}",
            if ui.model_override.is_some() {
                "本次任务"
            } else {
                "沿用角色"
            },
            c.provider.name
        ),
        None => format!("本次任务模型 · {model}"),
    };
    let bar = bar.child(picker::trigger(
        MODEL,
        Some(model),
        "model",
        help,
        max,
        (ui.menu == Some(Menu::Model)).then_some("work-model-menu"),
        |r| r.ui.workspace.toggle(Menu::Model),
    ));
    if !show_effort {
        return bar;
    }
    let label = picker::effort_label(
        ui.effort
            .or_else(|| current.and_then(|c| c.inherited(None))),
    );
    bar.child(picker::trigger(
        EFFORT,
        (!compact).then_some(label),
        "sliders-horizontal",
        label.to_owned(),
        104.0,
        (ui.menu == Some(Menu::Effort)).then_some("work-effort-menu"),
        |r| r.ui.workspace.toggle(Menu::Effort),
    ))
}

fn entry(
    key: String,
    label: &str,
    index: usize,
    selected: Option<bool>,
    action: impl Fn(&mut Root, &mut Tx) + 'static,
) -> El {
    picker::entry(key, label, index, selected, move |root, tx| {
        root.ui.workspace.menu = None;
        tx.focus(PROMPT, false);
        action(root, tx);
    })
}

pub(super) fn models(root: &Root, mut list: El) -> El {
    let pool = &root.app.models;
    let selected = root.ui.workspace.model_override.as_ref();
    let mut count = 0;
    if pool.loading || pool.provider_write_pending {
        list = list.child(heading("正在读取模型…"));
    } else if !online(root) {
        list = list.child(heading("连接恢复后可以选择模型。"));
    } else if !supports_override(root) {
        list = list.child(heading(OLD_SERVER));
    } else if !pool.providers_ready {
        list = list.child(heading("无法读取供应商，请在模型设置中刷新。"));
    } else {
        for provider in pool
            .providers
            .iter()
            .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm)
        {
            if model_ids(provider).next().is_none() {
                continue;
            }
            list = list.child(heading(&provider.name));
            for id in model_ids(provider) {
                let selection = WorkModelSelection {
                    provider_id: provider.id.clone(),
                    model_id: id.into(),
                };
                let active = selected == Some(&selection);
                list = list.child(entry(
                    format!("work-model-{count}"),
                    id,
                    count,
                    Some(active),
                    move |r, _| {
                        let launch = super::launch(r);
                        if supports_override(r)
                            && r.app
                                .models
                                .work_choice(
                                    launch.tier,
                                    launch.route,
                                    Some(&selection),
                                )
                                .is_some()
                        {
                            r.ui.workspace.model_override = Some(selection.clone());
                            reconcile(r);
                        }
                    },
                ));
                count += 1;
            }
        }
        if count == 0 {
            list = list.child(heading("请先添加或启用语言模型。"));
        }
    }
    list = list.child(widgets::divider());
    if selected.is_some() {
        list = list.child(entry(
            "work-model-auto".into(),
            "恢复按角色分配",
            count,
            None,
            |r, _| {
                r.ui.workspace.model_override = None;
                if supports_override(r) {
                    reconcile(r);
                } else {
                    r.ui.workspace.effort = None;
                }
            },
        ));
        count += 1;
    }
    list.child(entry(
        "work-manage-models".into(),
        "管理模型",
        count,
        None,
        |r, tx| shell::go_settings(r, crate::app::state::SettingsTab::Models, tx),
    ))
}

pub(super) fn efforts(root: &Root, mut list: El) -> El {
    let current = choice(root);
    let selected = root.ui.workspace.effort;
    let default = if root.ui.workspace.model_override.is_some() {
        "模型默认"
    } else {
        "沿用角色"
    };
    let label = current.and_then(|c| c.inherited(None)).map_or_else(
        || default.to_owned(),
        |v| format!("{default} · {}", composer::effort_name(v)),
    );
    list = list.child(heading("本次任务的思考强度")).child(entry(
        "work-effort-default".into(),
        &label,
        0,
        Some(selected.is_none()),
        |r, _| {
            r.ui.workspace.effort = None;
        },
    ));
    if !online(root) {
        return list.child(heading("连接后可以选择思考强度。"));
    }
    if !supports_override(root) {
        return list.child(heading(OLD_SERVER));
    }
    let Some(current) = current else {
        return list.child(heading(if mixed(root) {
            "各角色使用自己的设置。为本次任务指定一个模型后，可以统一选择思考强度。"
        } else {
            "请先在左侧的模型菜单中选择或添加语言模型。"
        }));
    };
    let caps = current.capabilities();
    if caps.efforts.is_empty() {
        return list.child(heading("此接口未开放强度设置。"));
    }
    for (i, &level) in caps.efforts.iter().enumerate() {
        let label = format!("{}  ·  {}", composer::effort_name(level), level.as_str());
        list = list.child(entry(
            format!("work-effort-{}", level.as_str()),
            &label,
            i + 1,
            Some(selected == Some(level)),
            move |r, _| {
                if choice(r).is_some_and(|c| c.capabilities().efforts.contains(&level)) {
                    r.ui.workspace.effort = Some(level);
                }
            },
        ));
    }
    list
}
