//! Model pool: providers (write-only keys) and simplified Chat / Work bindings.

use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{
    AuthMode, BindingSource, ModelProviderKind, ModelProviderView, PutModelBindingsRequest,
    ReasoningEffort, StoredProviderDialect, UpsertModelBinding, UpsertModelProvider,
};
use crate::app::panels::{PanelRead, PanelWrite};
use crate::app::model_choice::{capabilities, effective_enabled, model_ids};
use crate::app::{Command, ConnPhase, ToastKind};
use crate::ui::Root;
use crate::ui::state::{KeyRemoval, ProviderForm};
use crate::ui::{adapter, icons, shell, tokens, widgets};

use crate::ui::settings_view::{
    actions, connection_note, error_note, field, hint, ready, section,
};
use crate::ui::widgets::{Tone, button, chip};

mod profiles;
mod provider;
use provider::{custom_search, provider_credentials, provider_problem};

pub(super) fn profile_saved(root: &mut Root, provider_id: &str, model_id: &str) {
    if root
        .ui
        .model_profile_form
        .as_ref()
        .is_some_and(|f| f.provider_id == provider_id && f.model_id == model_id)
    {
        profiles::close_profile_editor(root);
    }
}

/// Enter settings -> Models through normal history. Returning restores the
/// originating editor and never submits a draft on the user's behalf.
pub(super) fn setup_button() -> El {
    widgets::button_tx("设置模型", Tone::Secondary, |root, tx| {
        shell::go_settings(root, crate::app::state::SettingsTab::Models, tx);
    })
    .key("setup-model")
    .help("还没有启用语言模型，设置期间会保留草稿")
    .h(28.0)
    .px(9.0)
    .radius(tokens::RADIUS_PILL)
}

pub fn content(root: &Root) -> El {
    let models = &root.app.models;
    let mut body = col().key("model-settings").gap(tokens::S6);
    if !ready(root) {
        body = body.child(connection_note(root).key("models-connection"));
    } else if models.loading {
        body = body.child(
            hint("正在读取供应商…")
                .key("providers-loading")
                .role("status"),
        );
    } else if let Some(error) = &models.error {
        body = body.child(error_note(error, refresh).key("providers-error"));
    }
    let can_add = ready(root)
        && !models.provider_write_pending
        && !models.loading
        && !root.ui.settings.provider_open;
    let mut providers = col().key("providers").w_full().gap(tokens::S3).child(
        row()
            .w_full()
            .gap(tokens::S2)
            .items_center()
            .child(section("供应商"))
            .child(el().grow(1.0))
            .child(icons::button("refresh-cw", "刷新模型", refresh).disabled(
                !ready(root)
                    || models.loading
                    || models.provider_write_pending
                    || writing_binding(root),
            ))
            .child(
                button("添加供应商", Tone::Secondary, |r| {
                    if !ready(r)
                        || r.ui.settings.provider_open
                        || r.app.models.provider_write_pending
                    {
                        return;
                    }
                    replace_form(r, ProviderForm::default());
                    r.ui.settings.provider_open = true;
                })
                .key("add-provider")
                .disabled(!can_add),
            ),
    );
    if root.ui.settings.provider_open {
        providers = providers.child(provider_form(root));
    } else if models.providers.is_empty()
        && ready(root)
        && !models.loading
        && models.error.is_none()
    {
        providers = providers.child(
            hint("添加并启用一个语言模型供应商，Chat 和 Work 就能使用它。").key("providers-empty"),
        );
    }
    for (i, p) in models.providers.iter().enumerate() {
        if i > 0 {
            providers =
                providers.child(widgets::divider().key(format!("provider-divider-{}", p.id)));
        }
        providers = providers.child(provider_row(root, p));
    }
    body = body.child(providers);
    let public_search_enabled = root
        .app
        .models
        .settings
        .get("search_allow_public_fallback")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let search_toggle = col()
        .key("search-public-fallback")
        .w_full()
        .gap(tokens::S1)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(tokens::S2)
                .child(section("联网搜索兜底"))
                .child(el().grow(1.0))
                .child(
                    chip(
                        if public_search_enabled {
                            "允许免 Key 公共搜索兜底：开"
                        } else {
                            "允许免 Key 公共搜索兜底：关"
                        },
                        public_search_enabled,
                        move |r| {
                            if ready(r) {
                                adapter::dispatch(
                                    r,
                                    Command::SetSearchPublicFallback {
                                        enabled: !public_search_enabled,
                                    },
                                );
                            }
                        },
                    )
                    .key("search-public-fallback-toggle")
                    .disabled(!ready(root)),
                ),
        )
        .child(hint(
            "未配置搜索 API Key 或付费源限流时，按 Keenable Public → Exa Hosted MCP → DuckDuckGo HTML 顺序兜底。注意：Keenable Public 与 Exa Hosted MCP 均无零数据留存（ZDR）保证，且会按 IP 记录或限流查询词；关闭后仅使用已配置的搜索供应商或环境变量源。",
        ));
    body = body.child(widgets::divider()).child(search_toggle);
    if ready(root) && !models.bindings_ready {
        if root.app.panel_read_pending(&PanelRead::Bindings) {
            body = body.child(
                hint("正在读取模型设置…")
                    .key("bindings-loading")
                    .role("status"),
            );
        } else {
            body = body.child(
                error_note("模型设置未能加载。", |r| {
                    adapter::dispatch(r, Command::LoadBindings)
                })
                .key("bindings-error"),
            );
        }
    } else if !models.providers.is_empty() || !models.bindings.is_empty() {
        body = body
            .child(widgets::divider())
            .child(role_settings(root));
    }
    body
}

fn refresh(r: &mut Root) {
    if ready(r) {
        adapter::dispatch(r, Command::LoadProviders);
        adapter::dispatch(r, Command::LoadBindings);
        adapter::dispatch(r, Command::LoadSettings);
    }
}

fn provider_row(root: &Root, p: &ModelProviderView) -> El {
    let id = p.id.clone();
    let version = p.updated_at_ms;
    let generation = root.ui.provider_form_generation;
    let testing = root
        .app
        .panel_read_pending(&PanelRead::ProviderTest(id.clone()));
    let busy = !ready(root) || root.app.models.provider_write_pending || root.app.models.loading;
    let editing = root.ui.settings.provider_open;
    let confirm = root
        .ui
        .settings
        .provider_delete
        .as_ref()
        .is_some_and(|(i, t)| i == &id && *t == version);
    let t = tokens::tokens();
    let mut block = col().key(format!("provider-{id}")).w_full().gap(tokens::S2);
    let status = if !p.enabled {
        "已停用"
    } else if p.has_api_key {
        "已配置密钥"
    } else {
        "无密钥"
    };
    let mut info = col()
        .min_w(0.0)
        .grow(1.0)
        .gap(tokens::S1)
        .child(
            text(p.name.clone())
                .font(tokens::body())
                .color(t.text)
                .wrap_anywhere(),
        )
        .child(hint(&format!(
            "{} · {} · {}",
            kind_label(p.kind),
            dialect_name(&p.dialect),
            status
        )));
    if p.kind != ModelProviderKind::Search && !p.default_model.is_empty() {
        info = info.child(hint(&p.default_model));
    }
    let mut line = row().w_full().gap(tokens::S1).items_center().child(info);
    let test_id = id.clone();
    let edit_id = id.clone();
    let delete_id = id.clone();
    let (test_label, testing_label, test_hint) = match p.kind {
        ModelProviderKind::ImageGen => ("检查配置", "检查中…", "仅检查地址格式和启用状态，不会生成图片"),
        ModelProviderKind::Llm => ("测试连接", "测试中…", "向默认模型发送一次简短请求，可能计费"),
        ModelProviderKind::Search => ("测试搜索", "测试中…", "发送一次搜索请求，可能计费"),
    };
    if !confirm {
        line = line
            .child(
                button(
                    if testing { testing_label } else { test_label },
                    Tone::Ghost,
                    move |r| {
                        if ready(r)
                            && !r.ui.settings.provider_open
                            && !r.app.models.provider_write_pending
                            && !r.app.models.loading
                            && !r.app.panel_read_pending(&PanelRead::ProviderTest(test_id.clone()))
                            && provider_by_id(r, &test_id)
                                .is_some_and(|p| p.updated_at_ms == version)
                        {
                            adapter::dispatch(
                                r,
                                Command::TestProvider {
                                    id: test_id.clone(),
                                },
                            );
                        }
                    },
                )
                .key(format!("provider-test-{id}"))
                .label(test_label)
                .help(test_hint)
                .disabled(busy || testing || editing),
            )
            .child(
                icons::button("pencil", "编辑供应商", move |r| {
                    if ready(r) && !r.ui.settings.provider_open {
                        edit_provider(r, generation, &edit_id, version);
                    }
                })
                .disabled(busy || editing),
            )
            .child(
                icons::button("trash", "删除供应商", move |r| {
                    if ready(r)
                        && !r.ui.settings.provider_open
                        && !r.app.models.provider_write_pending
                    {
                        r.ui.settings.provider_delete = Some((delete_id.clone(), version));
                    }
                })
                .disabled(busy || editing),
            );
    }
    block = block.child(line);
    if confirm {
        block = block.child(
            actions()
                .child(hint("确定删除这个供应商？"))
                .child(button("取消", Tone::Ghost, |r| {
                    r.ui.settings.provider_delete = None
                }))
                .child(
                    button("确认删除", Tone::Danger, move |r| {
                        if !ready(r)
                            || r.app.models.provider_write_pending
                            || r.ui.provider_form_generation != generation
                            || !r
                                .ui
                                .settings
                                .provider_delete
                                .as_ref()
                                .is_some_and(|(i, t)| i == &id && *t == version)
                            || !provider_by_id(r, &id).is_some_and(|p| p.updated_at_ms == version)
                        {
                            return;
                        }
                        r.ui.settings.provider_delete = None;
                        adapter::dispatch(r, Command::DeleteProvider { id: id.clone() });
                    })
                    .disabled(busy),
                ),
        );
    }
    if let Some(result) = root.app.models.test_results.get(&p.id)
        && result.kind == p.kind
    {
        block = block.child(
            hint(&result.message)
                .role("status")
                .color(if result.ok { t.success } else { t.warn }),
        );
    }
    if p.kind == ModelProviderKind::Llm && !editing && !confirm {
        block = block.child(profiles::model_rows_for_provider(root, p));
    }
    block
}

fn provider_form(root: &Root) -> El {
    let form = &root.ui.provider_form;
    let generation = root.ui.provider_form_generation;
    let editing = form.original.is_some();
    let mut panel = col()
        .key(format!("provider-form-{generation}"))
        .w_full()
        .gap(tokens::S2);
    let cancel = button("取消", Tone::Ghost, move |r| {
        cancel_provider(r, generation)
    });
    if root.app.models.provider_write_pending {
        return panel.child(hint("正在保存供应商…").role("status"));
    }
    if !form_current(root) {
        return panel
            .child(hint("连接或原记录已变更，请取消后重新选择供应商。"))
            .child(cancel);
    }
    if !editing {
        let mut kinds = actions().role("radiogroup").label("类型");
        for kind in [
            ModelProviderKind::Llm,
            ModelProviderKind::Search,
            ModelProviderKind::ImageGen,
        ] {
            kinds = kinds.child(
                chip(kind_label(kind), form.kind == kind, move |r| {
                    if let Some(f) = active_form(r, generation)
                        && f.kind != kind
                        && f.original.is_none()
                    {
                        f.kind = kind;
                        f.dialect = match kind {
                            ModelProviderKind::Llm => StoredProviderDialect::OpenAiCompatible,
                            ModelProviderKind::Search => StoredProviderDialect::Tavily,
                            ModelProviderKind::ImageGen => StoredProviderDialect::CustomHttp,
                        };
                        f.key = TextEdit::new("");
                        f.key_removal = KeyRemoval::Keep;
                        f.supports_vision = false;
                        f.supports_reasoning = kind == ModelProviderKind::Llm;
                        f.models = TextEdit::new("");
                        f.default_model = TextEdit::new("");
                        r.ui.provider_form_generation = generation.wrapping_add(1);
                    }
                })
                .role("radio"),
            );
        }
        panel = panel.child(kinds);
    }
    let mut protocols = actions().role("radiogroup").label("接口协议");
    use StoredProviderDialect::*;
    let options: &[StoredProviderDialect] = match form.kind {
        ModelProviderKind::Llm => &[OpenAiCompatible, OpenAiResponses, DeepSeek],
        ModelProviderKind::Search => &[Tavily, Brave, Exa, Searxng, Keenable, CustomHttp],
        ModelProviderKind::ImageGen => &[CustomHttp],
    };
    for protocol in options
        .iter()
        .chain((!options.contains(&form.dialect)).then_some(&form.dialect))
    {
        let value = protocol.clone();
        protocols = protocols.child(
            chip(
                dialect_name(protocol),
                protocol == &form.dialect,
                move |r| {
                    if let Some(f) = active_form(r, generation)
                        && f.dialect != value
                    {
                        f.dialect = value.clone();
                        r.ui.provider_form_generation = generation.wrapping_add(1);
                    }
                },
            )
            .role("radio"),
        );
    }
    panel = panel
        .child(protocols)
        .child(provider_field(
            generation,
            "name",
            "名称",
            &form.name,
            |f| &mut f.name,
        ))
        .child(provider_field(
            generation,
            "base",
            if provider::is_custom_search(form) {
                "完整搜索接口地址（含路径）"
            } else if provider::is_keenable_search(form) {
                "接口地址（留空默认 https://api.keenable.ai）"
            } else {
                "接口地址（Base URL）"
            },
            &form.base_url,
            |f| &mut f.base_url,
        ))
        .child(provider_credentials(form, generation));
    if form.kind == ModelProviderKind::Llm {
        let mut auths = actions().role("radiogroup").label("鉴权方式");
        for (label, mode) in [
            ("Bearer", AuthMode::Bearer),
            ("x-api-key", AuthMode::XApiKey),
            ("api-key", AuthMode::ApiKeyHeader),
            ("Query", AuthMode::QueryParam),
            ("无鉴权", AuthMode::None),
        ] {
            auths = auths.child(
                chip(label, form.auth_mode == mode, move |r| {
                    if let Some(f) = active_form(r, generation) {
                        f.auth_mode = mode;
                    }
                })
                .role("radio"),
            );
        }
        panel = panel.child(auths);
    }
    if form.kind != ModelProviderKind::Search {
        panel = panel.child(provider_field(
            generation,
            "models",
            "模型 ID（多个用逗号分隔）",
            &form.models,
            |f| &mut f.models,
        ));
    } else if form.dialect == StoredProviderDialect::CustomHttp {
        panel = panel.child(custom_search(form, generation));
    } else if provider::is_keenable_search(form) {
        panel = panel.child(provider::keenable_notice());
    }
    let expanded = root.ui.settings.provider_options;
    panel = panel.child(actions().child(button(
        if expanded {
            "收起选项"
        } else {
            "供应商选项"
        },
        Tone::Ghost,
        move |r| {
            if active_form(r, generation).is_some() {
                r.ui.settings.provider_options = !r.ui.settings.provider_options;
            }
        },
    )));
    if expanded {
        let mut flags = actions().child(chip(
            if form.enabled {
                "已启用"
            } else {
                "已停用"
            },
            form.enabled,
            move |r| {
                if let Some(f) = active_form(r, generation) {
                    f.enabled = !f.enabled;
                }
            },
        ));
        if form.kind == ModelProviderKind::Llm {
            flags = flags
                .child(chip("图片输入", form.supports_vision, move |r| {
                    if let Some(f) = active_form(r, generation) {
                        f.supports_vision = !f.supports_vision;
                    }
                }))
                .child(chip("允许指定思考强度", form.supports_reasoning, move |r| {
                    if let Some(f) = active_form(r, generation) {
                        f.supports_reasoning = !f.supports_reasoning;
                    }
                }));
        }
        if form.kind != ModelProviderKind::Search {
            panel = panel.child(provider_field(
                generation,
                "default",
                "默认模型 ID（留空使用第一个模型）",
                &form.default_model,
                |f| &mut f.default_model,
            ));
        }
        panel = panel.child(flags);
        if form.kind == ModelProviderKind::Llm {
            panel = panel.child(hint("Chat 和 Work 始终提供权限范围内的工具。关闭强度设置只会省略强度参数。"));
        }
    }
    let problem = provider_problem(form);
    if let Some(message) = problem {
        panel = panel.child(hint(message).role("status").color(tokens::tokens().warn));
    }
    panel.child(
        actions()
            .w_full()
            .child(el().grow(1.0))
            .child(cancel)
            .child(
                button(
                    if editing {
                        "保存修改"
                    } else {
                        "保存供应商"
                    },
                    Tone::Primary,
                    move |r| submit_provider(r, generation),
                )
                .key("provider-save")
                .disabled(
                    !ready(root)
                        || problem.is_some()
                        || form.name.text.trim().is_empty()
                        || provider::effective_base_url(form).is_empty(),
                ),
            ),
    )
}

fn provider_field(
    generation: u64,
    key: &str,
    label: &str,
    value: &TextEdit,
    select: fn(&mut ProviderForm) -> &mut TextEdit,
) -> El {
    let t = tokens::tokens();
    text_input(value, tokens::body())
        .single_line()
        .key(format!("provider-{key}-{generation}"))
        .label(label)
        .placeholder(label, t.text_tertiary)
        .color(t.text)
        .h(36.0)
        .w_full()
        .min_w(0.0)
        .px(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .on_edit_opt(move |r: &mut Root| active_form(r, generation).map(select))
}

fn writing_binding(r: &Root) -> bool {
    r.app.panel_write_pending(&PanelWrite::Binding)
}

fn may_bind(r: &Root) -> bool {
    ready(r)
        && r.app.models.bindings_ready
        && !writing_binding(r)
        && !r.app.models.loading
        && !r.app.models.provider_write_pending
        && r.app.models.error.is_none()
}

const ROLES: &[(&str, &str)] = &[
    ("chat", "Chat"),
    ("work_standard", "Work"),
];

fn active_role(root: &Root) -> &'static str {
    if root.ui.binding_role.text.trim() == "work_standard" {
        "work_standard"
    } else {
        "chat"
    }
}

fn select_role(r: &mut Root, role: &str) {
    let role = if role == "work_standard" {
        "work_standard"
    } else {
        "chat"
    };
    let old = r.app.models.bindings.iter().find(|b| b.role == role);
    let ui = &mut r.ui;
    ui.settings.binding_delete = None;
    ui.model_manual_id = false;
    ui.binding_role = TextEdit::new(role);
    ui.binding_provider = TextEdit::new(old.map(|b| b.provider_id.clone()).unwrap_or_default());
    ui.binding_model = TextEdit::new(old.map(|b| b.model_id.clone()).unwrap_or_default());
    ui.binding_effort = old.and_then(|b| b.reasoning_effort);
    ui.binding_temp_bps = TextEdit::new(
        old.and_then(|b| b.temperature_bps)
            .map(|v| (f64::from(v) / 10_000.0).to_string())
            .unwrap_or_default(),
    );
    ui.binding_max_tokens = TextEdit::new(
        old.and_then(|b| b.max_output_tokens)
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    ui.binding_params_explicit = Some(role.to_owned());
}

fn skip_reason_label(reason: Option<&str>) -> Option<&'static str> {
    match reason {
        Some("binding_provider_disabled") => Some("原绑定的供应商已停用"),
        Some("binding_provider_missing") => Some("原绑定的供应商已不存在"),
        Some("binding_provider_wrong_kind") => Some("原绑定的供应商类型不匹配"),
        Some("binding_provider_no_enabled_model") => Some("原绑定的供应商没有可用模型"),
        Some("model_profile_disabled") => Some("原绑定的模型已在独立配置中停用"),
        _ => None,
    }
}

fn resolved_summary(root: &Root, role: &str) -> (String, bool) {
    let role_name = |r: &str| if r == "work_standard" { "Work" } else { "Chat" };
    if let Some(info) = root.app.models.resolved_info_for(role) {
        let model_pair = match (&info.provider_name, &info.model_id) {
            (Some(p), Some(m)) => format!("{p} · {m}"),
            (None, Some(m)) => m.clone(),
            _ => "未解析".to_owned(),
        };
        return match info.source {
            BindingSource::Explicit => (format!("当前使用 {model_pair}"), false),
            BindingSource::FallbackRole => {
                let target = info
                    .resolved_role
                    .as_deref()
                    .map_or("默认绑定", role_name);
                if let Some(skip) = skip_reason_label(info.reason.as_deref()) {
                    (format!("{skip}，已自动回退至 {target}：{model_pair}"), true)
                } else {
                    (format!("未单独指定，已自动沿用 {target}：{model_pair}"), false)
                }
            }
            BindingSource::AutoProvider => {
                if let Some(skip) = skip_reason_label(info.reason.as_deref()) {
                    (format!("{skip}，已自动选择可用模型：{model_pair}"), true)
                } else {
                    (format!("自动选择可用模型：{model_pair}"), false)
                }
            }
            BindingSource::Unavailable => (
                skip_reason_label(info.reason.as_deref())
                    .map(|s| format!("{s}，且当前没有其他可用的语言模型。"))
                    .unwrap_or_else(|| "当前没有可用的语言模型，请先添加或启用供应商。".to_owned()),
                true,
            ),
        };
    }

    // Offline / pre-metadata fallback: derive locally from loaded providers & bindings.
    let order = if role == "work_standard" {
        ["work_standard", "chat"]
    } else {
        ["chat", "work_standard"]
    };
    let explicit = root.app.models.bindings.iter().find(|b| b.role == role);
    if let Some(b) = explicit {
        if let Some(p) = provider_by_id(root, &b.provider_id) {
            if !p.enabled {
                let fallback = root
                    .app
                    .models
                    .providers
                    .iter()
                    .find(|cand| cand.enabled && cand.kind == ModelProviderKind::Llm)
                    .and_then(|cand| {
                        let m = model_ids(cand).find(|id| effective_enabled(cand, id))?;
                        Some(format!("{} · {m}", cand.name))
                    });
                return match fallback {
                    Some(pair) => (format!("原绑定的供应商已停用，将自动回退至：{pair}"), true),
                    None => ("原绑定的供应商已停用，且当前没有可用模型。".to_owned(), true),
                };
            }
            if !b.model_id.trim().is_empty() && !effective_enabled(p, &b.model_id) {
                return ("原绑定的模型已在独立配置中停用，服务将尝试自动回退。".to_owned(), true);
            }
            let shown_model = if b.model_id.trim().is_empty() {
                model_ids(p).next().unwrap_or("默认")
            } else {
                b.model_id.as_str()
            };
            return (format!("当前使用 {} · {shown_model}", p.name), false);
        }
        return ("原绑定的供应商已不存在，服务将尝试自动回退。".to_owned(), true);
    }
    for candidate in order.iter().skip(1) {
        if let Some(b) = root.app.models.bindings.iter().find(|b| b.role == *candidate)
            && let Some(p) = provider_by_id(root, &b.provider_id)
            && p.enabled
            && p.kind == ModelProviderKind::Llm
        {
            let resolved_model = if b.model_id.trim().is_empty() {
                model_ids(p).find(|id| effective_enabled(p, id))
            } else {
                effective_enabled(p, &b.model_id).then_some(b.model_id.as_str())
            };
            let Some(mid) = resolved_model else {
                continue;
            };
            return (
                format!(
                    "未单独指定，将自动沿用 {}：{} · {}",
                    role_name(candidate),
                    p.name,
                    mid
                ),
                false,
            );
        }
    }
    if let Some(p) = root
        .app
        .models
        .providers
        .iter()
        .find(|p| p.enabled && p.kind == ModelProviderKind::Llm)
        && let Some(mid) = model_ids(p).find(|id| effective_enabled(p, id))
    {
        return (format!("自动选择可用模型：{} · {mid}", p.name), false);
    }
    ("当前没有可用的语言模型，请先添加或启用供应商。".to_owned(), true)
}

fn role_settings(root: &Root) -> El {
    let ui = &root.ui;
    let role = active_role(root);
    let mut body = col()
        .key("role-settings")
        .w_full()
        .gap(tokens::S3)
        .child(section("默认模型与参数"));

    let legacy_count = root.app.models.legacy_binding_count();
    if legacy_count > 0 {
        body = body.child(
            hint(&format!(
                "检测到 {legacy_count} 条旧版细分角色绑定仍在库中保留（后台兼容回退继续生效，界面已精简为 Chat 与 Work）。"
            ))
            .key("legacy-bindings-note"),
        );
    }

    if writing_binding(root) {
        return body.child(hint("正在保存模型设置…").key("binding-saving").role("status"));
    }

    let mut roles = actions().key("binding-roles").role("radiogroup").label("模型配置");
    for &(name, label) in ROLES {
        roles = roles.child(
            chip(label, role == name, move |r| {
                if may_bind(r)
                    && (r.ui.binding_role.text.trim() != name
                        || r.ui.binding_params_explicit.is_none())
                {
                    select_role(r, name);
                }
            })
            .key(format!("binding-role-{name}"))
            .role("radio"),
        );
    }
    body = body.child(roles);

    let (summary, warn) = resolved_summary(root, role);
    let previous = root.app.models.bindings.iter().find(|b| b.role == role);
    let summary_el = hint(&summary).color(if warn {
        tokens::tokens().warn
    } else {
        tokens::tokens().text_secondary
    });

    if let Some(b) = previous {
        let target = b.role.clone();
        if ui.settings.binding_delete.as_deref() == Some(role) {
            body = body.child(
                actions()
                    .key("binding-confirm-delete")
                    .child(hint("移除该指定模型并恢复自动选择？"))
                    .child(button("取消", Tone::Ghost, |r| {
                        r.ui.settings.binding_delete = None
                    }))
                    .child(button("确认移除", Tone::Danger, move |r| {
                        if may_bind(r)
                            && r.ui.settings.binding_delete.as_deref() == Some(target.as_str())
                        {
                            r.ui.settings.binding_delete = None;
                            adapter::dispatch(
                                r,
                                Command::DeleteBinding {
                                    role: target.clone(),
                                },
                            );
                        }
                    })),
            );
        } else {
            body = body.child(
                actions()
                    .key("binding-current")
                    .child(summary_el)
                    .child(button("恢复自动选择", Tone::Ghost, move |r| {
                        r.ui.settings.binding_delete = Some(target.clone())
                    })),
            );
        }
    } else {
        body = body.child(summary_el.key("binding-auto"));
    }

    if !may_bind(root) {
        return body;
    }

    body = body.child(
        hint(match role {
            "work_standard" => "用于 Work 后台任务。未单独指定时自动沿用 Chat。",
            _ => "对所有 Chat 生效，会话内已选的思考强度优先于这里的默认值。",
        })
        .key("binding-description"),
    );

    if ui.binding_params_explicit.as_deref() != Some(role) && previous.is_some() {
        return body.child(
            actions().key("binding-edit").child(button("修改参数", Tone::Secondary, move |r| {
                if may_bind(r) {
                    select_role(r, role);
                }
            })),
        );
    }

    let mut providers = actions().key("binding-providers").child(hint("供应商"));
    let mut found = false;
    for p in root
        .app
        .models
        .providers
        .iter()
        .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm)
    {
        found = true;
        let id = p.id.clone();
        let default = model_ids(p)
            .find(|mid| effective_enabled(p, mid))
            .unwrap_or_default()
            .to_owned();
        providers = providers.child(
            chip(&p.name, ui.binding_provider.text == id, move |r| {
                if may_bind(r) && r.ui.binding_provider.text != id {
                    r.ui.binding_provider = TextEdit::new(id.clone());
                    r.ui.binding_model = TextEdit::new(default.clone());
                    r.ui.model_manual_id = false;
                    r.ui.binding_params_explicit = Some(active_role(r).to_owned());
                }
            })
            .key(format!("binding-provider-{}", p.id)),
        );
    }
    if !found {
        return body.child(hint("尚未接入已启用的语言模型供应商。").key("binding-unavailable"));
    }
    body = body.child(providers);

    let selected = provider_by_id(root, &ui.binding_provider.text)
        .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm);
    if let Some(p) = selected {
        let listed: Vec<&str> = model_ids(p)
            .filter(|mid| effective_enabled(p, mid))
            .collect();
        let current_model = ui.binding_model.text.trim();
        let in_listed = !current_model.is_empty() && listed.iter().any(|id| *id == current_model);
        if !listed.is_empty() {
            let mut options = actions().key("binding-options");
            for (index, id) in listed.iter().copied().enumerate() {
                let value = id.to_owned();
                options = options.child(
                    chip(id, current_model == id, move |r| {
                        r.ui.binding_model = TextEdit::new(value.clone());
                        r.ui.model_manual_id = false;
                        r.ui.binding_params_explicit = Some(active_role(r).to_owned());
                    })
                    .key(format!("binding-option-{index}-{id}")),
                );
            }
            options = options.child(
                button(
                    if ui.model_manual_id {
                        "收起手动输入"
                    } else {
                        "手动输入模型 ID"
                    },
                    Tone::Ghost,
                    |r| r.ui.model_manual_id = !r.ui.model_manual_id,
                )
                .key("binding-toggle-manual-model"),
            );
            body = body.child(options);
        }
        if listed.is_empty() || ui.model_manual_id || (!current_model.is_empty() && !in_listed) {
            body = body.child(field(
                "binding-model",
                "模型 ID",
                &ui.binding_model,
                "模型 ID 或网关别名",
                |r| &mut r.ui.binding_model,
            ));
        }
        if !current_model.is_empty() {
            let pid = p.id.clone();
            let mid = current_model.to_owned();
            body = body.child(
                actions().child(
                    button("为此模型独立配置", Tone::Ghost, move |r| {
                        profiles::open_profile_editor(r, &pid, &mid);
                    })
                    .key("binding-configure-model"),
                ),
            );
            if let Some(form) = root
                .ui
                .model_profile_form
                .as_ref()
                .filter(|f| f.provider_id == p.id && f.model_id == current_model)
            {
                body = body.child(profiles::profile_editor_with_prefix(
                    root,
                    form,
                    "binding-profile",
                ));
            }
            body = generation_controls(root, body, p);
        }
    }

    body.child(
        actions()
            .key("binding-submit")
            .w_full()
            .child(el().grow(1.0))
            .child(
                button("保存设置", Tone::Primary, |r| {
                    if !may_bind(r) {
                        return;
                    }
                    match parse_binding(r) {
                        Ok(binding) => {
                            if !provider_by_id(r, &binding.provider_id)
                                .is_some_and(|p| p.enabled && p.kind == ModelProviderKind::Llm)
                            {
                                r.app.toast(ToastKind::Warning, "请重新选择可用的供应商");
                                return;
                            }
                            put_binding(r, binding);
                        }
                        Err(message) => r.app.toast(ToastKind::Warning, message),
                    }
                })
                .disabled(selected.is_none() || ui.binding_model.text.trim().is_empty()),
            ),
    )
}

fn generation_controls(root: &Root, mut body: El, p: &ModelProviderView) -> El {
    let ui = &root.ui;
    let caps = capabilities(p, &ui.binding_model.text);
    let value = caps.normalize(ui.binding_effort);
    if caps.efforts.is_empty() {
        body = body.child(
            hint(if p.supports_reasoning {
                "当前接口没有可调的思考强度。"
            } else {
                "此供应商未启用「允许指定思考强度」，将使用模型默认值。"
            })
            .key("binding-no-effort"),
        );
    } else {
        let mut effort = actions().key("binding-efforts").child(hint("思考强度"));
        for level in std::iter::once(None).chain(caps.efforts.iter().copied().map(Some)) {
            let name = level.map_or("默认", super::composer::effort_name);
            let option = chip(name, value == level, move |r| {
                r.ui.binding_params_explicit = Some(active_role(r).to_owned());
                r.ui.binding_effort = level;
            })
            .key(format!(
                "binding-effort-{}",
                level.map_or("default", ReasoningEffort::as_str)
            ));
            effort = effort.child(if let Some(v) = level {
                option.help(v.as_str())
            } else {
                option.help("不指定强度，使用模型默认值")
            });
        }
        body = body.child(effort);
    }
    if caps.allows_temperature(value) {
        body = body
            .child(hint("温度").key("binding-temperature-label"))
            .child(field(
                "temperature",
                "温度",
                &ui.binding_temp_bps,
                "0 到 2，例如 0.7，留空使用默认值",
                |r| &mut r.ui.binding_temp_bps,
            ));
    } else {
        body = body.child(
            hint("当前模型或思考模式下不发送温度参数。").key("binding-no-temperature"),
        );
    }
    body.child(hint("单次最大输出（含推理消耗）").key("binding-token-label"))
        .child(field(
            "max-tokens",
            "最大输出 Token",
            &ui.binding_max_tokens,
            "Token 数，留空使用模型默认值",
            |r| &mut r.ui.binding_max_tokens,
        ))
}

fn put_binding(root: &mut Root, binding: UpsertModelBinding) {
    adapter::dispatch(
        root,
        Command::PutBindings {
            req: PutModelBindingsRequest {
                bindings: vec![binding],
            },
        },
    );
}

fn provider_by_id<'a>(root: &'a Root, id: &str) -> Option<&'a ModelProviderView> {
    if id.trim().is_empty() {
        return None;
    }
    root.app.models.providers.iter().find(|p| p.id == id)
}

fn replace_form(root: &mut Root, form: ProviderForm) {
    root.ui.provider_form_generation = root.ui.provider_form_generation.wrapping_add(1);
    root.ui.settings.provider_open = form.original.is_some();
    root.ui.settings.provider_options = false;
    root.ui.settings.provider_delete = None;
    root.ui.provider_form = form;
}

fn edit_provider(root: &mut Root, generation: u64, id: &str, updated_at_ms: u64) {
    if root.app.models.provider_write_pending || root.ui.provider_form_generation != generation {
        return;
    }
    let Some(record) = provider_by_id(root, id).filter(|p| p.updated_at_ms == updated_at_ms) else {
        root.app
            .toast(ToastKind::Warning, "供应商已变更，请刷新后重新选择");
        return;
    };
    if !root.ui.provider_form.invalidated && root.ui.provider_form.original.as_ref() == Some(record)
    {
        return;
    }
    let form = ProviderForm {
        original: Some(record.clone()),
        name: TextEdit::new(record.name.clone()),
        base_url: TextEdit::new(record.base_url.clone()),
        models: TextEdit::new(record.models.join(", ")),
        default_model: TextEdit::new(record.default_model.clone()),
        search_post: record.search_config.get("method").and_then(serde_json::Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("POST")),
        query_param: TextEdit::new(record.search_config.get("query_param")
            .and_then(serde_json::Value::as_str).unwrap_or("q")),
        results_field: TextEdit::new(record.search_config.get("results_field")
            .and_then(serde_json::Value::as_str).unwrap_or("results")),
        kind: record.kind,
        dialect: record.dialect.clone(),
        auth_mode: record.auth_mode,
        supports_vision: record.supports_vision,
        supports_reasoning: record.supports_reasoning,
        enabled: record.enabled,
        ..Default::default()
    };
    replace_form(root, form);
}

pub(super) fn provider_saved(root: &mut Root, generation: u64) {
    if root.ui.provider_form_generation == generation {
        replace_form(root, ProviderForm::default());
    }
}

fn cancel_provider(root: &mut Root, generation: u64) {
    if !root.app.models.provider_write_pending && root.ui.provider_form_generation == generation {
        replace_form(root, ProviderForm::default());
    }
}

pub(super) fn provider_deleted(root: &mut Root, id: &str) {
    if root
        .ui
        .provider_form
        .original
        .as_ref()
        .is_some_and(|p| p.id == id)
    {
        replace_form(root, ProviderForm::default());
    }
}

pub(super) fn provider_connection_changed(root: &mut Root) {
    root.ui.provider_form_generation = root.ui.provider_form_generation.wrapping_add(1);
    root.ui.settings.provider_delete = None;
    root.ui.settings.binding_delete = None;
    root.ui.settings.advanced = false;
    root.ui.settings.model_picker = false;
    root.ui.settings.memory_delete = None;
    let form = &mut root.ui.provider_form;
    form.key = TextEdit::new("");
    form.key_removal = KeyRemoval::Keep;
    form.drop_headers_for = None;
    form.invalidated = form.original.is_some();
}

fn form_current(root: &Root) -> bool {
    let form = &root.ui.provider_form;
    !form.invalidated
        && form
            .original
            .as_ref()
            .is_none_or(|old| provider_by_id(root, &old.id) == Some(old))
}

fn active_form(root: &mut Root, generation: u64) -> Option<&mut ProviderForm> {
    if root.ui.provider_form_generation != generation
        || root.app.models.provider_write_pending
        || !form_current(root)
    {
        return None;
    }
    Some(&mut root.ui.provider_form)
}

fn prepare_provider(root: &mut Root, generation: u64) -> Option<UpsertModelProvider> {
    let form = active_form(root, generation)?;
    if [
        &form.name,
        &form.base_url,
        &form.models,
        &form.default_model,
        &form.key,
    ]
    .into_iter()
    .any(TextEdit::is_composing)
        || (provider::is_custom_search(form)
            && (form.query_param.is_composing() || form.results_field.is_composing()))
    {
        root.app.toast(ToastKind::Info, "请先确认输入法中的文字");
        return None;
    }
    let name = form.name.text.trim().to_owned();
    let base_url = provider::effective_base_url(form).to_owned();
    if name.is_empty() || base_url.is_empty() {
        root.app.toast(ToastKind::Warning, "名称与 Base URL 必填");
        return None;
    }
    if let Some(problem) = provider_problem(form) {
        root.app.toast(ToastKind::Warning, problem);
        return None;
    }

    let original = form.original.as_ref();
    let models = match original {
        Some(p) if p.models.join(", ") == form.models.text => p.models.clone(),
        _ => form
            .models
            .text
            .split([',', '，'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>(),
    };
    let default_model = match original {
        Some(p) if p.default_model == form.default_model.text => p.default_model.clone(),
        _ if form.default_model.text.trim().is_empty() => {
            models.first().cloned().unwrap_or_default()
        }
        _ => form.default_model.text.trim().to_owned(),
    };
    let key = form.key.text.trim();
    let extra_headers = original
        .filter(|p| p.base_url == base_url)
        .map(|p| p.extra_headers.clone())
        .unwrap_or_default();
    let req = UpsertModelProvider {
        id: original.map(|p| p.id.clone()),
        name,
        kind: form.kind,
        dialect: form.dialect.clone(),
        auth_mode: form.auth_mode,
        base_url,
        default_model,
        models,
        supports_vision: form.supports_vision,
        supports_reasoning: form.supports_reasoning,
        // Compatibility metadata only. It is never a switch for Chat or Work.
        supports_tools: form.kind == ModelProviderKind::Llm || original.is_some_and(|p| p.supports_tools),
        // API §4.4: null preserves the old key, an empty string would erase it.
        api_key: if form.key_removal == KeyRemoval::Clear {
            Some(String::new())
        } else {
            (!key.is_empty()).then(|| key.to_owned())
        },
        extra_headers,
        search_config: provider::search_config(form),
        enabled: form.enabled,
    };
    form.key = TextEdit::new("");
    form.key_removal = KeyRemoval::Keep;
    form.drop_headers_for = None;
    // Retire the input and click handlers from this particular render even
    // when dispatch fails synchronously. The adapter captures the new generation.
    root.ui.provider_form_generation = generation.wrapping_add(1);
    Some(req)
}

fn submit_provider(root: &mut Root, generation: u64) {
    if root.app.is_preview()
        || root.app.conn.phase != ConnPhase::Ready
        || root.app.conn.resync_pending.is_some()
        || root.app.client().is_none()
    {
        root.app.toast(ToastKind::Warning, "连接恢复后再保存供应商");
        return;
    }
    if let Some(req) = prepare_provider(root, generation) {
        adapter::dispatch(root, Command::UpsertProvider { req });
    }
}

fn kind_label(kind: ModelProviderKind) -> &'static str {
    match kind {
        ModelProviderKind::Llm => "语言模型",
        ModelProviderKind::Search => "搜索",
        ModelProviderKind::ImageGen => "图像生成",
    }
}

fn dialect_name(dialect: &StoredProviderDialect) -> &'static str {
    match dialect {
        StoredProviderDialect::OpenAiCompatible => "OpenAI 兼容",
        StoredProviderDialect::DeepSeek => "DeepSeek",
        StoredProviderDialect::OpenAiResponses => "OpenAI Responses",
        StoredProviderDialect::Tavily => "Tavily",
        StoredProviderDialect::Brave => "Brave",
        StoredProviderDialect::Exa => "Exa",
        StoredProviderDialect::Searxng => "SearXNG",
        StoredProviderDialect::Keenable => "Keenable",
        StoredProviderDialect::CustomHttp => "自定义 HTTP",
    }
}

#[cfg(test)]
fn prepare_binding(root: &Root) -> Option<UpsertModelBinding> {
    parse_binding(root).ok()
}

fn temperature_bps(input: &str) -> Result<u16, &'static str> {
    const INVALID: &str = "温度须在 0 到 2 之间，最多四位小数";
    let (integer, fraction) = input.split_once('.').unwrap_or((input, ""));
    if (integer.is_empty() && fraction.is_empty()) || fraction.len() > 4
        || !integer.bytes().chain(fraction.bytes()).all(|v| v.is_ascii_digit()) {
        return Err(INVALID);
    }
    let whole = if integer.is_empty() { 0 } else { integer.parse::<u16>().map_err(|_| INVALID)? };
    if whole > 2 { return Err(INVALID); }
    let digits = fraction.bytes().fold(0u16, |n, d| n * 10 + u16::from(d - b'0'));
    let bps = whole * 10_000 + digits * 10u16.pow(4 - fraction.len() as u32);
    (bps <= 20_000).then_some(bps).ok_or(INVALID)
}

fn parse_binding(root: &Root) -> Result<UpsertModelBinding, &'static str> {
    let ui = &root.ui;
    if [
        &ui.binding_role,
        &ui.binding_provider,
        &ui.binding_model,
        &ui.binding_temp_bps,
        &ui.binding_max_tokens,
    ]
    .into_iter()
    .any(TextEdit::is_composing)
    {
        return Err("请先确认输入法中的文字");
    }
    let role = ui.binding_role.text.trim();
    if role != "chat" && role != "work_standard" {
        return Err("仅支持配置 Chat 与 Work 默认模型");
    }
    let provider_id = ui.binding_provider.text.trim();
    let model_id = ui.binding_model.text.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        return Err("供应商和模型均不能为空");
    }
    let provider = provider_by_id(root, provider_id)
        .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm)
        .ok_or("请重新选择可用的供应商")?;
    let caps = capabilities(provider, model_id);
    let explicit = ui.binding_params_explicit.as_deref() == Some(role);
    let previous = (!explicit)
        .then(|| root.app.models.bindings.iter().find(|b| b.role == role))
        .flatten();
    let reasoning_effort =
        caps.normalize(ui.binding_effort.or_else(|| previous.and_then(|b| b.reasoning_effort)));
    let temp = ui.binding_temp_bps.text.trim();
    let temperature_bps = if !caps.allows_temperature(reasoning_effort) {
        None
    } else if temp.is_empty() {
        previous.and_then(|b| b.temperature_bps)
    } else {
        Some(temperature_bps(temp)?)
    };
    let max_tok = ui.binding_max_tokens.text.trim();
    let max_output_tokens = if max_tok.is_empty() {
        previous.and_then(|b| b.max_output_tokens)
    } else {
        let v = max_tok
            .parse::<u32>()
            .map_err(|_| "最大输出 Token 须为 1 到 4294967295 的整数")?;
        if v == 0 {
            return Err("最大输出 Token 须为正整数");
        }
        Some(u64::from(v))
    };
    Ok(UpsertModelBinding {
        role: role.to_owned(),
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        reasoning_effort,
        temperature_bps,
        max_output_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::panels::PanelWrite;

    fn provider(id: &str) -> ModelProviderView {
        ModelProviderView {
            id: id.into(),
            name: "同名供应商".into(),
            kind: ModelProviderKind::Search,
            dialect: StoredProviderDialect::Brave,
            auth_mode: AuthMode::Bearer,
            base_url: format!("https://{id}.example.org"),
            default_model: "second".into(),
            models: vec!["first".into(), "second".into()],
            supports_vision: true,
            supports_reasoning: false,
            supports_tools: false,
            has_api_key: true,
            api_key_hint: Some("••••hint".into()),
            extra_headers: [("X-Region".into(), "west".into())].into_iter().collect(),
            search_config: serde_json::json!({"region": "west"}),
            model_profiles: Vec::new(),
            enabled: false,
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    fn two_providers() -> Root {
        let mut root = Root::new();
        root.app.models.providers = vec![provider("a"), provider("b")];
        root
    }

    fn edit(root: &mut Root, id: &str) -> u64 {
        let generation = root.ui.provider_form_generation;
        edit_provider(root, generation, id, 2);
        root.ui.provider_form_generation
    }

    #[test]
    fn rebinding_preserves_only_the_requested_roles_settings_and_waits_for_ime() {
        use crate::api::dto::{ModelBinding, ReasoningEffort};
        let mut root = two_providers();
        for provider in &mut root.app.models.providers {
            provider.kind = ModelProviderKind::Llm;
            provider.dialect = StoredProviderDialect::OpenAiCompatible;
            provider.supports_reasoning = true;
            provider.enabled = true;
        }
        root.app.models.bindings.push(ModelBinding {
            role: "chat".into(),
            provider_id: "a".into(),
            model_id: "first".into(),
            reasoning_effort: Some(ReasoningEffort::High),
            temperature_bps: Some(0),
            max_output_tokens: Some(512),
            updated_at_ms: 2,
        });
        root.ui.binding_role = TextEdit::new(" chat ");
        root.ui.binding_provider = TextEdit::new(" b ");
        root.ui.binding_model = TextEdit::new(" second ");
        let binding = prepare_binding(&root).unwrap();
        assert_eq!(binding.role, "chat");
        assert_eq!(binding.provider_id, "b");
        assert_eq!(binding.model_id, "second");
        assert_eq!(binding.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(binding.temperature_bps, Some(0));
        assert_eq!(binding.max_output_tokens, Some(512));
        root.ui.binding_role = TextEdit::new("work_standard");
        let binding = prepare_binding(&root).unwrap();
        assert!(binding.reasoning_effort.is_none());
        assert!(binding.temperature_bps.is_none());
        assert!(binding.max_output_tokens.is_none());
        for removed in ["dream", "vision", "search", "boost_default"] {
            root.ui.binding_role = TextEdit::new(removed);
            assert!(prepare_binding(&root).is_none());
        }
        root.ui.binding_role = TextEdit::new("chat");
        for index in 0..3 {
            let editing = match index {
                0 => &mut root.ui.binding_role,
                1 => &mut root.ui.binding_provider,
                _ => &mut root.ui.binding_model,
            };
            let _ = editing.ime(&rune::Ime::Preedit("未确认".into(), None, Vec::new()));
            assert!(prepare_binding(&root).is_none());
            root.ui.binding_role = TextEdit::new("chat");
            root.ui.binding_provider = TextEdit::new("b");
            root.ui.binding_model = TextEdit::new("second");
        }
    }

    #[test]
    fn quick_chat_binding_keeps_exact_effort_for_all_aliases_on_the_same_api() {
        let mut root = two_providers();
        let models = &mut root.app.models;
        let p = &mut models.providers[0];
        p.enabled = true;
        p.kind = ModelProviderKind::Llm;
        p.dialect = StoredProviderDialect::OpenAiCompatible;
        p.models = vec!["gpt-6-sol".into(), "gpt-6.3-astra".into()];
        p.supports_reasoning = true;
        assert!(models.rebind_chat("a", "gpt-6.3-astra").is_ok());
        assert!(models.rebind_chat("a", "gpt-6-sol").unwrap().reasoning_effort.is_none());
        models.bindings.push(crate::api::dto::ModelBinding {
            role: "chat".into(), provider_id: "a".into(), model_id: "second".into(),
            reasoning_effort: Some(ReasoningEffort::Off), temperature_bps: None,
            max_output_tokens: None, updated_at_ms: 1,
        });
        assert_eq!(models.rebind_chat("a", "gpt-6-sol").unwrap().reasoning_effort, Some(ReasoningEffort::Off));
        models.providers[0].supports_reasoning = false;
        assert!(models.rebind_chat("a", "gpt-6-sol").unwrap().reasoning_effort.is_none());
        models.providers[0].dialect = StoredProviderDialect::OpenAiResponses;
        assert!(models.rebind_chat("a", "gpt-6.3-astra").is_ok());
    }

    #[test]
    fn role_controls_match_saved_parameters_and_fallback_model() {
        let mut root = two_providers();
        let p = &mut root.app.models.providers[1];
        p.enabled = true;
        p.kind = ModelProviderKind::Llm;
        p.dialect = StoredProviderDialect::DeepSeek;
        p.supports_reasoning = true;
        p.default_model = "deepseek-flash".into();
        select_role(&mut root, "chat");
        root.ui.binding_provider = TextEdit::new("b");
        root.ui.binding_model = TextEdit::new("deepseek-flash");
        root.ui.binding_effort = Some(ReasoningEffort::Max);
        root.ui.binding_temp_bps = TextEdit::new("0.7");
        assert_eq!(parse_binding(&root).unwrap().temperature_bps, None);
        root.ui.binding_effort = Some(ReasoningEffort::Off);
        let saved = parse_binding(&root).unwrap();
        assert_eq!(saved.temperature_bps, Some(7000));
        assert_eq!(saved.reasoning_effort, Some(ReasoningEffort::Off));
        assert_eq!(temperature_bps("0.0001"), Ok(1));
        assert_eq!(temperature_bps("2"), Ok(20000));
        for input in ["2.0001", "1.00002", "NaN", "-1", "."] {
            assert!(temperature_bps(input).is_err());
        }
        root.ui.binding_max_tokens = TextEdit::new("4294967296");
        assert!(parse_binding(&root).is_err());
        let models = &mut root.app.models;
        assert_eq!(models.chat_choice().unwrap().id, "deepseek-flash");
        models.bindings.push(crate::api::dto::ModelBinding {
            role: "work_standard".into(), provider_id: "b".into(), model_id: "custom".into(),
            reasoning_effort: Some(ReasoningEffort::High), temperature_bps: None,
            max_output_tokens: None, updated_at_ms: 1,
        });
        assert_eq!(models.chat_choice().unwrap().id, "custom");
        assert_eq!(models.chat_effort(Some(ReasoningEffort::Medium)), Some(ReasoningEffort::Medium));
        models.bindings.push(crate::api::dto::ModelBinding {
            role: "dream".into(), provider_id: "b".into(), model_id: "custom".into(),
            reasoning_effort: None, temperature_bps: None,
            max_output_tokens: None, updated_at_ms: 1,
        });
        assert_eq!(models.legacy_binding_count(), 1);
        let (summary, _) = resolved_summary(&root, "chat");
        assert!(summary.contains("Work") && summary.contains("custom"));
    }

    #[test]
    fn editing_uses_selected_id_preserves_settings_and_never_echoes_the_hint() {
        let mut root = two_providers();
        let generation = edit(&mut root, "b");
        root.app.models.providers.reverse();
        assert!(root.ui.provider_form.key.text.is_empty());
        root.ui.provider_form.key = TextEdit::new("  ");
        root.ui.provider_form.name = TextEdit::new("改名");
        let req = prepare_provider(&mut root, generation).unwrap();
        let old = provider("b");
        assert_eq!(req.id.as_deref(), Some("b"));
        assert_eq!(req.name, "改名");
        assert_eq!(req.base_url, old.base_url);
        assert_eq!(req.kind, old.kind);
        assert_eq!(req.dialect, old.dialect);
        assert_eq!(req.models, old.models);
        assert_eq!(req.default_model, "second");
        assert!(req.supports_vision && !req.supports_reasoning && !req.supports_tools);
        assert_eq!(req.extra_headers, old.extra_headers);
        assert_eq!(req.search_config, old.search_config);
        assert!(!req.enabled);
        assert!(req.api_key.is_none());
    }

    #[test]
    fn switching_and_cancelling_drop_old_key_ime_and_late_input_events() {
        let mut root = two_providers();
        let a = edit(&mut root, "a");
        root.ui.provider_form.key = TextEdit::new("test-only");
        assert_eq!(edit(&mut root, "a"), a);
        assert!(!root.ui.provider_form.key.text.is_empty());
        let _ =
            root.ui
                .provider_form
                .name
                .ime(&rune::Ime::Preedit("未确认".into(), None, Vec::new()));
        assert!(prepare_provider(&mut root, a).is_none());
        let b = edit(&mut root, "b");
        assert!(!root.ui.provider_form.name.is_composing());
        assert!(root.ui.provider_form.key.text.is_empty());
        assert!(active_form(&mut root, a).is_none());
        root.ui.provider_form.key = TextEdit::new("another-test");
        cancel_provider(&mut root, a);
        provider_saved(&mut root, a);
        provider_deleted(&mut root, "a");
        assert_eq!(root.ui.provider_form_generation, b);
        assert!(!root.ui.provider_form.key.text.is_empty());
        cancel_provider(&mut root, b);
        assert!(root.ui.provider_form.original.is_none());
        assert!(root.ui.provider_form.key.text.is_empty());
        assert!(prepare_provider(&mut root, b).is_none());
    }

    #[test]
    fn edited_key_only_goes_to_its_original_record_and_is_dropped_after_submit() {
        let mut root = two_providers();
        let generation = edit(&mut root, "b");
        root.ui.provider_form.key = TextEdit::new("test-only");
        root.ui.provider_form.models = TextEdit::new("second, third");
        root.ui.provider_form.default_model = TextEdit::new("third");
        let request = prepare_provider(&mut root, generation).unwrap();
        assert_eq!(request.id.as_deref(), Some("b"));
        assert_eq!(request.api_key.as_deref(), Some("test-only"));
        assert_eq!(request.models, ["second", "third"]);
        assert_eq!(request.default_model, "third");
        assert!(root.ui.provider_form.key.text.is_empty());
        assert!(prepare_provider(&mut root, generation).is_none());
        let a = edit(&mut root, "a");
        assert!(prepare_provider(&mut root, a).unwrap().api_key.is_none());
    }

    #[test]
    fn new_provider_rejects_repeat_click_and_keeps_input_after_failure() {
        let mut root = two_providers();
        root.app.conn.phase = ConnPhase::Ready;
        let form = &mut root.ui.provider_form;
        form.name = TextEdit::new("同名供应商");
        form.base_url = TextEdit::new("https://new.example.org");
        form.models = TextEdit::new("new, fallback");
        form.key = TextEdit::new("  sample-key  ");
        let req = prepare_provider(&mut root, 0).unwrap();
        assert!(req.id.is_none());
        assert_eq!(req.default_model, "new");
        assert_eq!(req.api_key.as_deref(), Some("sample-key"));
        assert!(root.ui.provider_form.key.text.is_empty());
        assert!(prepare_provider(&mut root, 0).is_none());
        let saving = root.ui.provider_form_generation;
        let stamp = root.app.begin_panel_write(PanelWrite::Provider).unwrap();
        assert!(prepare_provider(&mut root, saving).is_none());
        edit_provider(&mut root, saving, "a", 2);
        cancel_provider(&mut root, saving);
        assert_eq!(root.ui.provider_form_generation, saving);
        assert!(root.app.finish_panel_write(&PanelWrite::Provider, stamp));
        assert_eq!(root.ui.provider_form.name.text, "同名供应商");
        let retry = prepare_provider(&mut root, saving).unwrap();
        assert!(retry.api_key.is_none());
        provider_saved(&mut root, saving);
        assert!(!root.ui.provider_form.name.text.is_empty());
        let fresh = root.ui.provider_form_generation;
        provider_saved(&mut root, fresh);
        assert!(root.ui.provider_form.name.text.is_empty());
    }

    #[test]
    fn new_language_model_requires_a_real_selection_and_accepts_chinese_commas() {
        let mut root = Root::new();
        root.ui.provider_form.name = TextEdit::new("模型");
        root.ui.provider_form.base_url = TextEdit::new("https://models.example.org");
        root.ui.provider_form.models = TextEdit::new(" ，, ");
        assert!(prepare_provider(&mut root, 0).is_none());
        root.ui.provider_form.models = TextEdit::new("one，two");
        let request = prepare_provider(&mut root, 0).unwrap();
        assert_eq!(request.default_model, "one");
        assert_eq!(request.models, ["one", "two"]);
    }

    #[test]
    fn custom_search_round_trips_known_and_extra_fields_without_a_model() {
        let mut root = two_providers();
        let p = &mut root.app.models.providers[0];
        p.dialect = StoredProviderDialect::CustomHttp;
        p.models.clear();
        p.default_model.clear();
        p.search_config = serde_json::json!({
            "method": "post", "query_param": "text", "results_field": "items", "region": "west"
        });
        let generation = edit(&mut root, "a");
        assert!(root.ui.provider_form.search_post);
        assert_eq!(root.ui.provider_form.query_param.text, "text");
        assert_eq!(root.ui.provider_form.results_field.text, "items");
        root.ui.provider_form.query_param = TextEdit::new("max_results");
        assert!(prepare_provider(&mut root, generation).is_none());
        root.ui.provider_form.query_param = TextEdit::new("");
        root.ui.provider_form.results_field = TextEdit::new("data");
        let request = prepare_provider(&mut root, generation).unwrap();
        assert_eq!(request.search_config, serde_json::json!({
            "method": "POST", "query_param": "q", "results_field": "data", "region": "west"
        }));
        assert!(request.models.is_empty() && request.default_model.is_empty());
    }

    #[test]
    fn changed_endpoint_requires_replacement_or_confirmed_removal_and_drops_headers() {
        for clear in [false, true] {
            let mut root = two_providers();
            let generation = edit(&mut root, "a");
            root.ui.provider_form.base_url = TextEdit::new("https://new.example.org");
            assert!(prepare_provider(&mut root, generation).is_none());
            root.ui.provider_form.drop_headers_for = Some("https://new.example.org".into());
            assert!(prepare_provider(&mut root, generation).is_none());
            if clear {
                root.ui.provider_form.key_removal = KeyRemoval::Confirm;
                assert!(prepare_provider(&mut root, generation).is_none());
                root.ui.provider_form.key_removal = KeyRemoval::Clear;
            } else {
                root.ui.provider_form.key = TextEdit::new("replacement");
            }
            root.ui.provider_form.base_url = TextEdit::new("https://different.example.org");
            assert!(prepare_provider(&mut root, generation).is_none());
            root.ui.provider_form.base_url = TextEdit::new("https://new.example.org");
            let req = prepare_provider(&mut root, generation).unwrap();
            assert_eq!(req.api_key.as_deref(), Some(if clear { "" } else { "replacement" }));
            assert!(req.extra_headers.is_empty());
        }
    }

    #[test]
    fn deleted_changed_and_disconnected_targets_never_fall_back_to_create() {
        for case in 0..3 {
            let mut root = two_providers();
            let generation = edit(&mut root, "a");
            root.ui.provider_form.key = TextEdit::new("test-only");
            match case {
                0 => root.app.models.providers.retain(|p| p.id != "a"),
                1 => root.app.models.providers[0].enabled = true,
                _ => {
                    provider_connection_changed(&mut root);
                    assert!(root.ui.provider_form.key.text.is_empty());
                }
            }
            assert!(!form_current(&root));
            assert!(prepare_provider(&mut root, generation).is_none());
            let latest = root.ui.provider_form_generation;
            assert!(prepare_provider(&mut root, latest).is_none());
            provider_deleted(&mut root, "a");
            assert!(root.ui.provider_form.original.is_none());
            assert!(root.ui.provider_form.key.text.is_empty());
        }
    }

    #[test]
    fn model_profile_url_change_guards_secrets_and_vision_uses_profile_override() {
        let mut p = provider("a");
        p.supports_vision = true;
        p.models = vec!["text-only".into(), "vision-ok".into()];
        let pf = crate::api::dto::ModelProfileView {
            provider_id: "a".into(),
            model_id: "text-only".into(),
            display_name: None,
            override_base_url: Some("https://old.example.org/v1".into()),
            has_override_api_key: true,
            override_api_key_hint: Some("sk-...99".into()),
            override_extra_headers: Some(std::collections::BTreeMap::from([(
                "x-custom".into(),
                "1".into(),
            )])),
            auth_mode: None,
            dialect_override: None,
            reasoning_replay_mode: crate::api::dto::ReasoningReplayMode::Auto,
            temperature_policy: crate::api::dto::TemperaturePolicy::Auto,
            output_token_field: crate::api::dto::OutputTokenField::Auto,
            supports_vision: Some(false),
            supports_documents: None,
            supports_reasoning: None,
            supports_tool_role_images: None,
            enabled: true,
            updated_at_ms: 1,
        };
        p.model_profiles.push(pf.clone());
        assert!(!crate::app::model_choice::effective_supports_vision(&p, "text-only"));
        assert!(crate::app::model_choice::effective_supports_vision(&p, "vision-ok"));

        let mut form =
            crate::ui::state::ModelProfileForm::from_existing("a".into(), "text-only".into(), Some(&pf));
        assert!(profiles::profile_problem(&form).is_none());
        form.override_base_url = TextEdit::new("https://new.example.org/v1");
        assert!(profiles::profile_problem(&form).is_some());
        form.key_removal = KeyRemoval::Clear;
        assert!(profiles::profile_problem(&form).is_some());
        form.clear_headers_override = true;
        assert!(profiles::profile_problem(&form).is_none());

        // Malformed header lines fail explicitly; valid re-entered headers satisfy the URL-change guard.
        form.clear_headers_override = false;
        form.override_extra_headers = TextEdit::new("not-a-header");
        assert!(profiles::profile_problem(&form).is_some());
        form.override_extra_headers = TextEdit::new("x-new: ok");
        assert!(profiles::profile_problem(&form).is_none());
        assert_eq!(
            profiles::parse_extra_headers("x-new: ok\n\nx-other: v2").unwrap()["x-other"],
            "v2"
        );
    }
}
