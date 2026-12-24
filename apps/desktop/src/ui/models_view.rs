//! Model pool: providers (write-only keys) and role bindings.

use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{
    ModelProviderKind, ModelProviderView, PutModelBindingsRequest, ReasoningEffort,
    StoredProviderDialect, UpsertModelBinding, UpsertModelProvider,
};
use crate::app::panels::PanelRead;
use crate::app::{Command, ConnPhase, ToastKind};
use crate::ui::Root;
use crate::ui::state::ProviderForm;
use crate::ui::{adapter, motion, tokens, widgets};

pub fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let mut pane = col()
        .key("models")
        .grow(1.0)
        .min_h(0.0)
        .h_full()
        .padding(tokens::S4)
        .gap(tokens::S3)
        .fill(t.bg);

    pane = pane.child(
        row()
            .w_full()
            .gap(tokens::S2)
            .items_center()
            .child(widgets::section_title("模型池"))
            .child(el().grow(1.0))
            .child(widgets::button(
                "刷新",
                widgets::Tone::Secondary,
                |root: &mut Root| {
                    adapter::dispatch(root, Command::LoadProviders);
                    adapter::dispatch(root, Command::LoadBindings);
                },
            )),
    );

    let mut body = col()
        .key("models-body")
        .grow(1.0)
        .min_h(0.0)
        .gap(tokens::S3)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });

    body = body.child(providers(root));
    body = body.child(provider_form(root));
    body = body.child(bindings(root));
    body = body.child(binding_form(root));

    pane.child(body)
}

fn providers(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("providers").w_full().gap(tokens::S1);
    list = list.child(widgets::caption(&format!(
        "供应商 {} 个",
        root.app.models.providers.len()
    )));

    for provider in &root.app.models.providers {
        let id = provider.id.clone();
        let edit_id = id.clone();
        let generation = root.ui.provider_form_generation;
        let updated_at_ms = provider.updated_at_ms;
        let busy = root.app.models.provider_write_pending;
        let test_id = provider.id.clone();
        let delete_id = provider.id.clone();
        let testing = root
            .app
            .panel_read_pending(&PanelRead::ProviderTest(provider.id.clone()));
        let key_state = if provider.has_api_key {
            provider
                .api_key_hint
                .clone()
                .unwrap_or_else(|| "已配置".into())
        } else {
            "未配置密钥".into()
        };
        list = list.child(
            col()
                .key(format!("provider-{id}"))
                .w_full()
                .gap(2.0)
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .border(1.0, t.separator)
                .child(
                    row()
                        .w_full()
                        .gap(tokens::S2)
                        .items_center()
                        .child(
                            text(provider.name.clone())
                                .font(tokens::body())
                                .color(t.text)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(
                            text(kind_label(provider.kind))
                                .font(tokens::caption())
                                .color(t.text_tertiary),
                        )
                        .child(
                            widgets::button("编辑", widgets::Tone::Secondary, move |root| {
                                edit_provider(root, generation, &edit_id, updated_at_ms);
                            })
                            .key(format!("edit-provider-{id}"))
                            .disabled(busy),
                        )
                        .child(
                            el().role("button")
                                .label("测试连通性")
                                .focusable(true)
                                .disabled(testing)
                                .h(20.0)
                                .px(tokens::S2)
                                .center()
                                .radius(tokens::RADIUS_SM)
                                .press(t.press_overlay)
                                .press_scale(motion::PRESS_SCALE)
                                .child(
                                    text(if testing { "测试中…" } else { "测试" })
                                        .font(tokens::caption())
                                        .color(t.text_secondary),
                                )
                                .on_press(move |root: &mut Root| {
                                    adapter::dispatch(
                                        root,
                                        Command::TestProvider {
                                            id: test_id.clone(),
                                        },
                                    );
                                }),
                        )
                        .child(
                            el().role("button")
                                .label("删除供应商")
                                .focusable(true)
                                .disabled(busy)
                                .h(20.0)
                                .px(tokens::S2)
                                .center()
                                .radius(tokens::RADIUS_SM)
                                .press(t.press_overlay)
                                .press_scale(motion::PRESS_SCALE)
                                .child(text("删除").font(tokens::caption()).color(t.text_secondary))
                                .on_press(move |root: &mut Root| {
                                    if root.app.models.provider_write_pending
                                        || root.ui.provider_form_generation != generation
                                        || !provider_by_id(root, &delete_id)
                                            .is_some_and(|p| p.updated_at_ms == updated_at_ms)
                                    {
                                        return;
                                    }
                                    adapter::dispatch(
                                        root,
                                        Command::DeleteProvider {
                                            id: delete_id.clone(),
                                        },
                                    );
                                }),
                        ),
                )
                .child(widgets::kv("供应商 ID", &provider.id))
                .child(widgets::kv("Base URL", &provider.base_url))
                .child(widgets::kv("默认模型", &provider.default_model))
                .child(widgets::kv("密钥", &key_state))
                .child(
                    root.app
                        .models
                        .test_results
                        .get(&provider.id)
                        .map(|result| {
                            text(format!(
                                "{} · {} ms · {}",
                                if result.ok { "可用" } else { "不可用" },
                                result.latency_ms,
                                result.message
                            ))
                            .font(tokens::caption())
                            .color(if result.ok { t.success } else { t.warn })
                            .wrap()
                        })
                        .unwrap_or_else(|| el().w(0.0)),
                ),
        );
    }
    list
}

fn provider_by_id<'a>(root: &'a Root, id: &str) -> Option<&'a ModelProviderView> {
    if id.trim().is_empty() {
        return None;
    }
    root.app.models.providers.iter().find(|p| p.id == id)
}

fn replace_form(root: &mut Root, form: ProviderForm) {
    root.ui.provider_form_generation = root.ui.provider_form_generation.wrapping_add(1);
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
        kind: record.kind,
        dialect: record.dialect.clone(),
        supports_vision: record.supports_vision,
        supports_reasoning: record.supports_reasoning,
        supports_tools: record.supports_tools,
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
    let form = &mut root.ui.provider_form;
    form.key = TextEdit::new("");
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

fn provider_form(root: &Root) -> El {
    let t = tokens::tokens();
    let generation = root.ui.provider_form_generation;
    let form = &root.ui.provider_form;
    let editing = form.original.is_some();
    let mut panel = col()
        .key(format!("provider-form-{generation}"))
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(widgets::section_title(if editing {
            "编辑供应商"
        } else {
            "新增供应商"
        }));
    if let Some(original) = &form.original {
        panel = panel.child(widgets::kv(
            "正在编辑",
            &format!("{} · {}", original.name, original.id),
        ));
    }
    if root.app.models.provider_write_pending {
        return panel.child(widgets::caption("正在更新供应商，请稍候…"));
    }
    let cancel = widgets::button(
        if editing { "取消编辑" } else { "清空" },
        widgets::Tone::Ghost,
        move |root| cancel_provider(root, generation),
    );
    if !form_current(root) {
        return panel
            .child(widgets::caption(
                "连接或记录已变更，请刷新后重新选择供应商。",
            ))
            .child(cancel);
    }
    if form
        .original
        .as_ref()
        .is_some_and(|p| p.has_api_key && p.base_url != form.base_url.text.trim())
        && form.key.text.trim().is_empty()
    {
        panel = panel.child(
            text("地址已变更。密钥留空会在新地址继续使用原密钥，请核对地址。")
                .font(tokens::caption())
                .color(t.warn)
                .wrap()
                .w_full(),
        );
    }

    let kind_bar = if !editing {
        let mut kb = row().gap(tokens::S1).items_center();
        for (kind, label) in [
            (ModelProviderKind::Llm, "LLM"),
            (ModelProviderKind::Search, "Search"),
            (ModelProviderKind::ImageGen, "Image"),
        ] {
            kb = kb.child(
                widgets::chip(label, form.kind == kind, move |root| {
                    if let Some(form) = active_form(root, generation) {
                        form.kind = kind;
                        form.dialect = match kind {
                            ModelProviderKind::Llm => StoredProviderDialect::OpenAiCompatible,
                            ModelProviderKind::Search => StoredProviderDialect::Tavily,
                            ModelProviderKind::ImageGen => StoredProviderDialect::CustomHttp,
                        };
                    }
                })
                .h(24.0)
                .px(tokens::S2),
            );
        }
        kb
    } else {
        row().child(widgets::caption(&format!("类型：{}", kind_label(form.kind))))
    };

    let dialect_label = format!("方言：{}", dialect_name(&form.dialect));
    let dialect = if form.kind == ModelProviderKind::Llm
        && matches!(
            form.dialect,
            StoredProviderDialect::OpenAiCompatible
                | StoredProviderDialect::DeepSeek
                | StoredProviderDialect::OpenAiResponses
        ) {
        widgets::chip(&dialect_label, false, move |root| {
            if let Some(form) = active_form(root, generation) {
                use StoredProviderDialect::*;
                form.dialect = match form.dialect {
                    OpenAiCompatible => DeepSeek,
                    DeepSeek => OpenAiResponses,
                    OpenAiResponses => OpenAiCompatible,
                    _ => return,
                };
            }
        })
    } else if form.kind == ModelProviderKind::Search {
        widgets::chip(&dialect_label, false, move |root| {
            if let Some(form) = active_form(root, generation) {
                use StoredProviderDialect::*;
                form.dialect = match form.dialect {
                    Tavily => Brave,
                    Brave => Exa,
                    Exa => Searxng,
                    Searxng => CustomHttp,
                    _ => Tavily,
                };
            }
        })
    } else {
        widgets::caption(&dialect_label)
    };
    let flags_bar = row()
        .gap(tokens::S1)
        .flex_wrap()
        .child(
            widgets::chip("视觉", form.supports_vision, move |root| {
                if let Some(form) = active_form(root, generation) {
                    form.supports_vision = !form.supports_vision;
                }
            })
            .h(24.0)
            .px(tokens::S2),
        )
        .child(
            widgets::chip("推理", form.supports_reasoning, move |root| {
                if let Some(form) = active_form(root, generation) {
                    form.supports_reasoning = !form.supports_reasoning;
                }
            })
            .h(24.0)
            .px(tokens::S2),
        )
        .child(
            widgets::chip("工具", form.supports_tools, move |root| {
                if let Some(form) = active_form(root, generation) {
                    form.supports_tools = !form.supports_tools;
                }
            })
            .h(24.0)
            .px(tokens::S2),
        )
        .child(
            widgets::chip(
                if form.enabled { "已启用" } else { "已禁用" },
                form.enabled,
                move |root| {
                    if let Some(form) = active_form(root, generation) {
                        form.enabled = !form.enabled;
                    }
                },
            )
            .h(24.0)
            .px(tokens::S2),
        );
    panel
        .child(kind_bar)
        .child(field(root, "name", "名称", |f| &mut f.name, &form.name))
        .child(field(
            root,
            "base",
            "Base URL",
            |f| &mut f.base_url,
            &form.base_url,
        ))
        .child(field(
            root,
            "models",
            "模型（逗号分隔）",
            |f| &mut f.models,
            &form.models,
        ))
        .child(field(
            root,
            "default",
            if editing {
                "默认模型"
            } else {
                "默认模型（留空使用第一个模型）"
            },
            |f| &mut f.default_model,
            &form.default_model,
        ))
        .child(
            text_input(&form.key, tokens::body())
                .key(format!("provider-key-{generation}"))
                .label("API Key")
                .placeholder(
                    if editing {
                        "新密钥（留空保留原密钥）"
                    } else {
                        "仅写入，不回显"
                    },
                    t.text_tertiary,
                )
                .color(t.text)
                .h(28.0)
                .px(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.bg)
                .w_full()
                .secure()
                .on_edit_opt(move |root: &mut Root| {
                    active_form(root, generation).map(|f| &mut f.key)
                }),
        )
        .child(flags_bar)
        .child(
            row()
                .gap(tokens::S2)
                .items_center()
                .child(dialect)
                .child(el().grow(1.0))
                .child(cancel)
                .child(widgets::button(
                    if editing {
                        "保存修改"
                    } else {
                        "新增供应商"
                    },
                    widgets::Tone::Primary,
                    move |root| submit_provider(root, generation),
                )),
        )
}

fn field(
    root: &Root,
    key: &str,
    label: &str,
    select: fn(&mut ProviderForm) -> &mut TextEdit,
    edit: &TextEdit,
) -> El {
    let t = tokens::tokens();
    let generation = root.ui.provider_form_generation;
    text_input(edit, tokens::body())
        .key(format!("provider-{key}-{generation}"))
        .label(label)
        .placeholder(label, t.text_tertiary)
        .color(t.text)
        .h(28.0)
        .px(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.bg)
        .w_full()
        .on_edit_opt(move |root: &mut Root| active_form(root, generation).map(select))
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
    {
        root.app.toast(ToastKind::Info, "请先确认输入法中的文字");
        return None;
    }
    let name = form.name.text.trim().to_owned();
    let base_url = form.base_url.text.trim().to_owned();
    if name.is_empty() || base_url.is_empty() {
        root.app.toast(ToastKind::Warning, "名称与 Base URL 必填");
        return None;
    }

    let original = form.original.as_ref();
    let models = match original {
        Some(p) if p.models.join(", ") == form.models.text => p.models.clone(),
        _ => form
            .models
            .text
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>(),
    };
    let default_model = match original {
        Some(p) if p.default_model == form.default_model.text => p.default_model.clone(),
        None if form.default_model.text.trim().is_empty() => {
            models.first().cloned().unwrap_or_default()
        }
        _ => form.default_model.text.trim().to_owned(),
    };
    let key = form.key.text.trim();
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
        supports_tools: form.supports_tools,
        // API §4.4: null preserves the old key, an empty string would erase it.
        api_key: (!key.is_empty()).then(|| key.to_owned()),
        extra_headers: original
            .map(|p| p.extra_headers.clone())
            .unwrap_or_default(),
        search_config: original.map_or_else(|| serde_json::json!({}), |p| p.search_config.clone()),
        enabled: form.enabled,
    };
    form.key = TextEdit::new("");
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

fn bindings(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("bindings").w_full().gap(tokens::S1);
    list = list.child(widgets::caption("角色绑定"));
    if !root.app.models.bindings_ready && root.app.models.bindings.is_empty() {
        return list.child(widgets::caption("正在加载角色绑定…"));
    }
    if root.app.models.bindings.is_empty() {
        return list.child(widgets::empty_state("暂无角色绑定", "在下方表单为 chat / work / dream 等角色指定模型"));
    }
    for binding in &root.app.models.bindings {
        let role = binding.role.clone();
        let edit_binding = binding.clone();
        list = list.child(
            row()
                .key(format!("binding-{role}"))
                .w_full()
                .padding(tokens::S2)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .child(
                    text(role.clone())
                        .font(tokens::mono())
                        .color(t.text)
                        .w(120.0)
                        .truncate(),
                )
                .child(
                    text(format!("{} · {}", binding.provider_id, binding.model_id))
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .truncate()
                        .grow(1.0),
                )
                .child(widgets::button("编辑", widgets::Tone::Ghost, move |root| {
                    root.ui.binding_role = TextEdit::new(edit_binding.role.clone());
                    root.ui.binding_provider = TextEdit::new(edit_binding.provider_id.clone());
                    root.ui.binding_model = TextEdit::new(edit_binding.model_id.clone());
                    root.ui.binding_effort = edit_binding.reasoning_effort;
                    root.ui.binding_temp_bps = TextEdit::new(
                        edit_binding
                            .temperature_bps
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                    );
                    root.ui.binding_max_tokens = TextEdit::new(
                        edit_binding
                            .max_output_tokens
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                    );
                    root.ui.binding_params_explicit = Some(edit_binding.role.clone());
                }))
                .child(
                    el().role("button")
                        .label("删除绑定")
                        .focusable(true)
                        .h(20.0)
                        .px(tokens::S2)
                        .center()
                        .radius(tokens::RADIUS_SM)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(text("删除").font(tokens::caption()).color(t.text_secondary))
                        .on_press(move |root: &mut Root| {
                            adapter::dispatch(root, Command::DeleteBinding { role: role.clone() });
                        }),
                ),
        );
    }
    list
}

fn kind_label(kind: ModelProviderKind) -> &'static str {
    match kind {
        ModelProviderKind::Llm => "LLM",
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
        StoredProviderDialect::CustomHttp => "自定义 HTTP",
    }
}

#[cfg(test)]
fn prepare_binding(root: &Root) -> Option<UpsertModelBinding> {
    parse_binding(root).ok()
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
    let model_id = ui.binding_model.text.trim();
    if role.is_empty() || provider_id.is_empty() || model_id.is_empty() {
        return Err("角色、供应商和模型均不能为空");
    }
    let explicit = ui.binding_params_explicit.as_deref() == Some(role);
    // Preserve previous nullable parameters only for quick rebinding when the
    // user has not explicitly opened or edited parameters for this role.
    let previous = (!explicit)
        .then(|| root.app.models.bindings.iter().find(|b| b.role == role))
        .flatten();
    let temp = ui.binding_temp_bps.text.trim();
    let temperature_bps = if temp.is_empty() {
        previous.and_then(|b| b.temperature_bps)
    } else {
        let v = temp
            .parse::<u16>()
            .map_err(|_| "温度(bps)须为 0–20000 的整数")?;
        if v > 20_000 {
            return Err("温度(bps)须为 0–20000 的整数");
        }
        Some(v)
    };
    let max_tok = ui.binding_max_tokens.text.trim();
    let max_output_tokens = if max_tok.is_empty() {
        previous.and_then(|b| b.max_output_tokens)
    } else {
        let v = max_tok
            .parse::<u64>()
            .map_err(|_| "最大输出 Token 须为正整数")?;
        if v == 0 {
            return Err("最大输出 Token 须为正整数");
        }
        Some(v)
    };
    let reasoning_effort = if explicit {
        ui.binding_effort
    } else {
        ui.binding_effort
            .or_else(|| previous.and_then(|b| b.reasoning_effort))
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

fn binding_form(root: &Root) -> El {
    let t = tokens::tokens();
    let current_role = root.ui.binding_role.text.trim();
    let mut role_chips = row().gap(tokens::S1).flex_wrap();
    for role in ["chat", "work", "dream", "vision", "search", "image"] {
        role_chips = role_chips.child(
            widgets::chip(role, current_role == role, move |root| {
                root.ui.binding_role = TextEdit::new(role);
            })
            .h(22.0)
            .px(tokens::S2),
        );
    }
    let current_prov = root.ui.binding_provider.text.trim();
    let mut prov_chips = row().gap(tokens::S1).flex_wrap();
    for p in &root.app.models.providers {
        let pid = p.id.clone();
        let def_model = p.default_model.clone();
        prov_chips = prov_chips.child(
            widgets::chip(&p.name, current_prov == p.id, move |root| {
                root.ui.binding_provider = TextEdit::new(pid.clone());
                if !def_model.is_empty() {
                    root.ui.binding_model = TextEdit::new(def_model.clone());
                }
            })
            .h(22.0)
            .px(tokens::S2),
        );
    }
    let mut model_chips = row().gap(tokens::S1).flex_wrap();
    if let Some(p) = provider_by_id(root, current_prov) {
        let cur_model = root.ui.binding_model.text.trim();
        for m in p.models.iter().take(8) {
            let mid = m.clone();
            model_chips = model_chips.child(
                widgets::chip(m, cur_model == m, move |root| {
                    root.ui.binding_model = TextEdit::new(mid.clone());
                })
                .h(22.0)
                .px(tokens::S2),
            );
        }
    }
    let effort_label = match root.ui.binding_effort {
        None => "思考：默认",
        Some(ReasoningEffort::Low) => "思考：低",
        Some(ReasoningEffort::Medium) => "思考：中",
        Some(ReasoningEffort::High) => "思考：高",
    };
    col()
        .key("binding-form")
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(widgets::section_title("绑定角色"))
        .child(role_chips)
        .child(prov_chips)
        .child(model_chips)
        .child(
            row()
                .gap(tokens::S2)
                .child(
                    text_input(&root.ui.binding_role, tokens::body())
                        .key("binding-role")
                        .label("角色")
                        .placeholder("chat", t.text_tertiary)
                        .color(t.text)
                        .h(28.0)
                        .px(tokens::S2)
                        .radius(tokens::RADIUS_SM)
                        .fill(t.bg)
                        .grow(1.0)
                        .on_edit(|root: &mut Root| &mut root.ui.binding_role),
                )
                .child(
                    text_input(&root.ui.binding_provider, tokens::body())
                        .key("binding-provider")
                        .label("供应商 ID")
                        .placeholder("选择上方供应商或输入 ID", t.text_tertiary)
                        .color(t.text)
                        .h(28.0)
                        .px(tokens::S2)
                        .radius(tokens::RADIUS_SM)
                        .fill(t.bg)
                        .grow(1.0)
                        .on_edit(|root: &mut Root| &mut root.ui.binding_provider),
                )
                .child(
                    text_input(&root.ui.binding_model, tokens::body())
                        .key("binding-model")
                        .label("模型 ID")
                        .placeholder("deepseek-chat", t.text_tertiary)
                        .color(t.text)
                        .h(28.0)
                        .px(tokens::S2)
                        .radius(tokens::RADIUS_SM)
                        .fill(t.bg)
                        .grow(1.0)
                        .on_edit(|root: &mut Root| &mut root.ui.binding_model),
                ),
        )
        .child(
            row()
                .gap(tokens::S2)
                .items_center()
                .flex_wrap()
                .child(
                    widgets::chip(effort_label, false, |root| {
                        let role = root.ui.binding_role.text.trim().to_owned();
                        if !role.is_empty() {
                            root.ui.binding_params_explicit = Some(role);
                        }
                        root.ui.binding_effort = match root.ui.binding_effort {
                            None => Some(ReasoningEffort::Low),
                            Some(ReasoningEffort::Low) => Some(ReasoningEffort::Medium),
                            Some(ReasoningEffort::Medium) => Some(ReasoningEffort::High),
                            Some(ReasoningEffort::High) => None,
                        };
                    })
                    .h(24.0),
                )
                .child(
                    text_input(&root.ui.binding_temp_bps, tokens::caption())
                        .label("温度(bps)")
                        .placeholder("温度 bps (0-20000)", t.text_tertiary)
                        .color(t.text)
                        .h(26.0)
                        .px(tokens::S2)
                        .radius(tokens::RADIUS_SM)
                        .fill(t.bg)
                        .w(140.0)
                        .on_edit(|root: &mut Root| {
                            let role = root.ui.binding_role.text.trim().to_owned();
                            if !role.is_empty() {
                                root.ui.binding_params_explicit = Some(role);
                            }
                            &mut root.ui.binding_temp_bps
                        }),
                )
                .child(
                    text_input(&root.ui.binding_max_tokens, tokens::caption())
                        .label("最大输出 Token")
                        .placeholder("最大输出 token", t.text_tertiary)
                        .color(t.text)
                        .h(26.0)
                        .px(tokens::S2)
                        .radius(tokens::RADIUS_SM)
                        .fill(t.bg)
                        .w(140.0)
                        .on_edit(|root: &mut Root| {
                            let role = root.ui.binding_role.text.trim().to_owned();
                            if !role.is_empty() {
                                root.ui.binding_params_explicit = Some(role);
                            }
                            &mut root.ui.binding_max_tokens
                        }),
                )
                .child(el().grow(1.0))
                .child(
                    widgets::button("绑定", widgets::Tone::Primary, |root: &mut Root| {
                        if !root.app.models.bindings_ready {
                            root.app.toast(ToastKind::Warning, "角色绑定尚未加载完成，请稍候");
                            return;
                        }
                        let binding = match parse_binding(root) {
                            Ok(b) => b,
                            Err(msg) => {
                                root.app.toast(ToastKind::Warning, msg);
                                return;
                            }
                        };
                        adapter::dispatch(
                            root,
                            Command::PutBindings {
                                req: PutModelBindingsRequest {
                                    bindings: vec![binding],
                                },
                            },
                        );
                    })
                    .disabled(!root.app.models.bindings_ready),
                ),
        )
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
