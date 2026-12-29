//! Model pool: providers (write-only keys) and role bindings.

use openo1_protocol::reasoning::SamplingControl;
use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{
    ModelProviderKind, ModelProviderView, PutModelBindingsRequest, ReasoningEffort,
    StoredProviderDialect, UpsertModelBinding, UpsertModelProvider,
};
use crate::app::panels::{PanelRead, PanelWrite};
use crate::app::model_choice::{capabilities, model_ids};
use crate::app::{Command, ConnPhase, Screen, ToastKind};
use crate::ui::Root;
use crate::ui::state::{KeyRemoval, ProviderForm};
use crate::ui::{adapter, icons, shell, tokens, widgets};

use crate::ui::settings_view::{
    actions, connection_note, error_note, field, hint, page, ready, section,
};
use crate::ui::widgets::{Tone, button, chip};

mod provider;
use provider::{custom_search, provider_credentials, provider_problem};

/// Enter settings through normal history. Returning restores the originating
/// editor and never submits a draft on the user's behalf.
pub(super) fn setup_button() -> El {
    widgets::button_tx("设置模型", Tone::Secondary, |root, tx| {
        shell::go(root, Screen::Models, tx);
    })
    .key("setup-model")
    .help("还没有启用语言模型，设置期间会保留草稿")
    .h(28.0)
    .px(9.0)
    .radius(tokens::RADIUS_PILL)
}

pub fn view(root: &Root) -> El {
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
            .child(default_model(root))
            .child(widgets::divider())
            .child(advanced(root));
    }
    page("models", body)
}

fn refresh(r: &mut Root) {
    if ready(r) {
        adapter::dispatch(r, Command::LoadProviders);
        adapter::dispatch(r, Command::LoadBindings);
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

fn default_model(root: &Root) -> El {
    let current = root.app.models.chat_choice();
    let label = current
        .map(|b| {
            let prefix = if b.binding.is_some_and(|v| v.role == "chat") { "" } else { "自动 · " };
            format!("{prefix}{} · {}", b.provider.name, b.id)
        })
        .unwrap_or_else(|| "自动选择可用模型".to_owned());
    let open = root.ui.settings.model_picker;
    let choices = root
        .app
        .models
        .providers
        .iter()
        .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm);
    let available = choices.clone().any(|p| model_ids(p).next().is_some());
    let mut block = col().w_full().gap(tokens::S3).child(
        row()
            .w_full()
            .items_center()
            .gap(tokens::S3)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(tokens::S1)
                    .child(section("Chat 默认模型"))
                    .child(hint(&label)),
            )
            .child(
                button(
                    if open { "收起" } else { "选择模型" },
                    Tone::Secondary,
                    |r| {
                        r.ui.settings.model_picker = !r.ui.settings.model_picker;
                    },
                )
                .disabled(!available || !may_bind(root) || root.ui.settings.advanced),
            ),
    );
    if !available {
        return block.child(hint("请启用至少一个已配置模型 ID 的语言模型供应商。"));
    }
    if open {
        for p in choices {
            if model_ids(p).next().is_none() {
                continue;
            }
            let mut options = actions().child(hint(&p.name));
            for model in model_ids(p) {
                let selected =
                    current.is_some_and(|b| b.provider.id == p.id && b.id == model);
                let pid = p.id.clone();
                let mid = model.to_owned();
                options = options.child(
                    chip(model, selected, move |r| {
                        if may_bind(r)
                            && r.ui.settings.model_picker
                            && !r.ui.settings.advanced
                        {
                            match r.app.models.rebind_chat(&pid, &mid) {
                                Ok(binding) => {
                                    r.ui.settings.model_picker = false;
                                    put_binding(r, binding);
                                }
                                Err(issue) => r.app.toast(ToastKind::Warning, issue),
                            }
                        }
                    })
                    .disabled(!may_bind(root) || selected),
                );
            }
            block = block.child(options);
        }
    }
    block
}

const ROLES: &[(&str, &str)] = &[
    ("chat", "Chat"),
    ("work_standard", "Work 标准"),
    ("boost_default", "Boost 默认"),
    ("boost_planner", "规划"),
    ("boost_investigator", "调查"),
    ("boost_implementer", "实现"),
    ("boost_verifier", "验证"),
    ("boost_adversarial_critic", "对抗评审"),
    ("boost_math_prover", "数学证明"),
    ("boost_synthesizer", "综合"),
    ("dream", "记忆整理"),
    ("vision", "视觉"),
    ("search", "搜索"),
];

fn select_role(r: &mut Root, role: &str) {
    let old = r.app.models.bindings.iter().find(|b| b.role == role);
    let ui = &mut r.ui;
    ui.settings.binding_delete = None;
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

fn kind_for(role: &str) -> ModelProviderKind {
    match role {
        "search" => ModelProviderKind::Search,
        "image_gen" => ModelProviderKind::ImageGen,
        _ => ModelProviderKind::Llm,
    }
}

fn advanced(root: &Root) -> El {
    let ui = &root.ui;
    let expanded = ui.settings.advanced;
    let mut body = col().w_full().gap(tokens::S3).child(
        row()
            .w_full()
            .items_center()
            .gap(tokens::S2)
            .child(section("高级设置"))
            .child(el().grow(1.0))
            .child(
                button(
                    if expanded {
                        "收起"
                    } else {
                        "角色与参数"
                    },
                    Tone::Ghost,
                    |r| {
                        if !may_bind(r) {
                            return;
                        }
                        r.ui.settings.advanced = !r.ui.settings.advanced;
                        r.ui.settings.model_picker = false;
                        if r.ui.settings.advanced {
                            select_role(r, "chat");
                        }
                    },
                )
                .disabled(!may_bind(root)),
            ),
    );
    if writing_binding(root) {
        return body.child(hint("正在保存模型设置…").role("status"));
    }
    if !expanded || !may_bind(root) {
        return body;
    }
    let role = ui.binding_role.text.trim();
    let mut roles = actions().role("radiogroup").label("模型角色");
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
            .role("radio"),
        );
    }
    body = body.child(roles);
    let previous = root.app.models.bindings.iter().find(|b| b.role == role);
    if let Some(b) = previous {
        let provider =
            provider_by_id(root, &b.provider_id).map_or("供应商不可用", |p| p.name.as_str());
        let target = b.role.clone();
        if ui.settings.binding_delete.as_deref() == Some(role) {
            body = body.child(
                actions()
                    .child(hint("移除该角色的指定模型并恢复自动选择？"))
                    .child(button("取消", Tone::Ghost, |r| {
                        r.ui.settings.binding_delete = None
                    }))
                    .child(button("确认移除", Tone::Danger, move |r| {
                        if may_bind(r)
                            && r.ui.settings.binding_delete.as_deref() == Some(target.as_str())
                        {
                            r.ui.settings.binding_delete = None;
                            r.ui.settings.advanced = false;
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
                    .child(hint(&if role == "search" {
                        format!("当前使用 {provider}")
                    } else {
                        format!("当前使用 {provider} · {}", b.model_id)
                    }))
                    .child(button("恢复自动选择", Tone::Ghost, move |r| {
                        r.ui.settings.binding_delete = Some(target.clone())
                    })),
            );
        }
    } else {
        body = body.child(hint("此角色当前由服务自动选择模型。"));
    }
    if ui.binding_params_explicit.is_none() && previous.is_some() {
        // The adapter clears completed writes. Reopen from the saved DTO so
        // a second edit always starts from its actual nullable parameters.
        return body.child(
            actions().child(button("编辑角色设置", Tone::Secondary, |r| {
                if may_bind(r) {
                    let current = r.ui.binding_role.text.trim().to_owned();
                    select_role(r, &current);
                }
            })),
        );
    }
    let kind = kind_for(role);
    body = body.child(hint(match role {
        "search" => "优先使用选中的搜索服务，失败时会尝试其他已启用的搜索服务。",
        "vision" => "为记忆整理生成图片描述，每张最多 160 个 token。需要供应商支持图像输入。",
        "dream" => "后台整理记忆，默认最多输出 2048 个 token，实际还受每日额度限制。",
        "work_standard" => "Standard 和 Boost 的直接处理模式优先使用此模型，未指定时沿用 Chat。",
        "chat" => "对所有 Chat 生效。会话中已选的强度优先于这里的默认值。",
        "boost_default" => "Boost 未单独指定模型的角色优先使用此设置。",
        "boost_planner" | "boost_adversarial_critic" => "此角色供指定该分工的工作流使用。Boost 不调用此角色。",
        _ => "未指定时优先沿用 Boost 默认模型。",
    }));
    let mut providers = actions().child(hint("供应商"));
    let mut found = false;
    for p in root
        .app
        .models
        .providers
        .iter()
        .filter(|p| p.enabled && p.kind == kind && (role != "vision" || p.supports_vision))
    {
        found = true;
        let id = p.id.clone();
        let default = if kind == ModelProviderKind::Search {
            String::new()
        } else {
            model_ids(p).next().unwrap_or_default().to_owned()
        };
        providers = providers.child(chip(&p.name, ui.binding_provider.text == id, move |r| {
            if may_bind(r) && r.ui.binding_provider.text != id {
                r.ui.binding_provider = TextEdit::new(id.clone());
                r.ui.binding_model = TextEdit::new(default.clone());
            }
        }));
    }
    if !found {
        return body.child(hint("尚未接入适用于此角色的供应商。"));
    }
    body = body.child(providers);
    let selected =
        provider_by_id(root, &ui.binding_provider.text)
            .filter(|p| p.enabled && p.kind == kind && (role != "vision" || p.supports_vision));
    if let Some(p) = selected && kind == ModelProviderKind::Llm {
        let mut options = actions();
        for id in model_ids(p) {
            let value = id.to_owned();
            options = options.child(chip(id, ui.binding_model.text == id, move |r| {
                r.ui.binding_model = TextEdit::new(value.clone())
            }));
        }
        if model_ids(p).next().is_some() {
            body = body.child(options);
        }
        body = body.child(field(
            "binding-model", "模型 ID", &ui.binding_model,
            "模型 ID 或网关别名", |r| &mut r.ui.binding_model,
        ));
        if role != "vision" && !ui.binding_model.text.trim().is_empty() {
            body = generation_controls(root, body, p, role);
        }
    }
    body.child(
        actions().w_full().child(el().grow(1.0)).child(
            button("保存角色设置", Tone::Primary, |r| {
                if !may_bind(r) {
                    return;
                }
                match parse_binding(r) {
                    Ok(binding) => {
                        if !provider_by_id(r, &binding.provider_id)
                            .is_some_and(|p| p.enabled && p.kind == kind_for(&binding.role))
                        {
                            r.app.toast(ToastKind::Warning, "请重新选择可用的供应商");
                            return;
                        }
                        put_binding(r, binding);
                    }
                    Err(message) => r.app.toast(ToastKind::Warning, message),
                }
            })
            .disabled(selected.is_none() || (kind != ModelProviderKind::Search && ui.binding_model.text.trim().is_empty())),
        ),
    )
}

fn generation_controls(root: &Root, mut body: El, p: &ModelProviderView, role: &str) -> El {
    let ui = &root.ui;
    let caps = capabilities(p, &ui.binding_model.text);
    let value = if role == "dream" { None } else { caps.normalize(ui.binding_effort) };
    if role != "dream" {
        if caps.efforts.is_empty() {
            body = body.child(hint(if p.supports_reasoning {
                "当前接口没有可调的思考强度。"
            } else {
                "此供应商未启用「允许指定思考强度」，将使用模型默认值。"
            }));
        } else {
            let mut effort = actions().child(hint("思考强度"));
            for level in std::iter::once(None).chain(caps.efforts.iter().copied().map(Some)) {
                let name = level.map_or("默认", super::composer::effort_name);
                let option = chip(name, value == level, move |r| {
                    r.ui.binding_params_explicit = Some(r.ui.binding_role.text.trim().to_owned());
                    r.ui.binding_effort = level;
                }).key(format!("binding-effort-{}", level.map_or("default", ReasoningEffort::as_str)));
                effort = effort.child(if let Some(v) = level { option.help(v.as_str()) } else {
                    option.help("不指定强度，使用模型默认值")
                });
            }
            body = body.child(effort);
        }
    }
    let automatic = match role {
        "boost_default" | "boost_investigator" | "boost_implementer" | "boost_math_prover" => {
            caps.sampling_control(value)
        }
        _ => None,
    };
    if caps.allows_temperature(value) {
        body = body.child(hint("温度")).child(field(
            "temperature", "温度", &ui.binding_temp_bps,
            if automatic.is_some() { "0 到 2，例如 0.7" } else { "0 到 2，例如 0.7，留空使用默认值" },
            |r| &mut r.ui.binding_temp_bps,
        ));
    } else {
        body = body.child(hint("当前模型或思考模式下不发送温度参数。"));
    }
    match automatic {
        Some(SamplingControl::Temperature) => {
            body = body.child(hint("留空时，Boost 专员按任务类型和返修轮次自动调温。填写数值后使用指定温度。"));
        }
        Some(SamplingControl::TemperatureAndTopK { minimum_temperature }) => {
            body = body.child(hint("留空时，Boost 专员按任务和轮次调整温度与 Top-K。手动填写温度后，两项都停止自动调整。"));
            if minimum_temperature > 0.0 {
                body = body.child(hint(&format!("当前思考模式下，自动温度最低为 {minimum_temperature}。")));
            }
        }
        Some(SamplingControl::TopP) => {
            body = body.child(hint("当前思考模式下，Boost 专员按任务类型和返修轮次自动调整 Top-P。"));
        }
        None => {}
    }
    body.child(hint("单次最大输出（含推理消耗）")).child(field(
        "max-tokens", "最大输出 Token", &ui.binding_max_tokens,
        if role == "dream" { "1 到 4096，留空使用默认值" } else { "Token 数，留空使用模型默认值" },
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
    let provider_id = ui.binding_provider.text.trim();
    let model_id = if role == "search" { "" } else { ui.binding_model.text.trim() };
    if role.is_empty() || provider_id.is_empty() || (role != "search" && model_id.is_empty()) {
        return Err("角色、供应商和模型均不能为空");
    }
    let provider = provider_by_id(root, provider_id)
        .filter(|p| p.enabled && p.kind == kind_for(role))
        .ok_or("请重新选择可用的供应商")?;
    if role == "vision" && !provider.supports_vision {
        return Err("请选择支持图像输入的供应商");
    }
    let caps = capabilities(provider, model_id);
    let generation = provider.kind == ModelProviderKind::Llm && role != "vision";
    let explicit = ui.binding_params_explicit.as_deref() == Some(role);
    // Preserve previous nullable parameters only for quick rebinding when the
    // user has not explicitly opened or edited parameters for this role.
    let previous = (!explicit)
        .then(|| root.app.models.bindings.iter().find(|b| b.role == role))
        .flatten();
    let reasoning_effort = if generation && role != "dream" {
        caps.normalize(ui.binding_effort.or_else(|| previous.and_then(|b| b.reasoning_effort)))
    } else {
        None
    };
    let temp = ui.binding_temp_bps.text.trim();
    let temperature_bps = if !generation || !caps.allows_temperature(reasoning_effort) {
        None
    } else if temp.is_empty() {
        previous.and_then(|b| b.temperature_bps)
    } else {
        Some(temperature_bps(temp)?)
    };
    let max_tok = ui.binding_max_tokens.text.trim();
    let max_output_tokens = if !generation {
        None
    } else if max_tok.is_empty() {
        previous.and_then(|b| b.max_output_tokens)
    } else {
        let v = max_tok
            .parse::<u32>()
            .map_err(|_| "最大输出 Token 须为 1 到 4294967295 的整数")?;
        if v == 0 {
            return Err("最大输出 Token 须为正整数");
        }
        if role == "dream" && v > 4096 {
            return Err("记忆整理单次最多输出 4096 个 token");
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
        root.ui.binding_role = TextEdit::new("vision");
        let binding = prepare_binding(&root).unwrap();
        assert!(binding.reasoning_effort.is_none());
        assert!(binding.temperature_bps.is_none());
        assert!(binding.max_output_tokens.is_none());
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
        models.providers[0].enabled = true;
        select_role(&mut root, "search");
        root.ui.binding_provider = TextEdit::new("a");
        let search = parse_binding(&root).unwrap();
        assert!(search.model_id.is_empty() && search.reasoning_effort.is_none());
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
}
