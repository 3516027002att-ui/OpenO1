//! Expandable per-model profile rows inside `models_view` (independent endpoint,
//! credentials, auth mode, protocol/replay/temperature/output field, capabilities,
//! and "copy as standalone provider").

use std::collections::BTreeMap;

use openo1_protocol::ProviderDialect;
use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{
    AuthMode, ModelProviderKind, ModelProviderView, OutputTokenField, ReasoningReplayMode,
    StoredProviderDialect, TemperaturePolicy, UpsertModelProfile,
};
use crate::app::model_choice::{effective_enabled, effective_supports_vision, model_ids, profile_for};
use crate::app::panels::PanelWrite;
use crate::app::{Command, ToastKind};
use crate::ui::Root;
use crate::ui::state::{KeyRemoval, ModelProfileForm, ProviderForm};
use crate::ui::{adapter, tokens};

use super::{actions, button, chip, hint, ready, replace_form};
use crate::ui::widgets::Tone;

pub(super) fn open_profile_editor(root: &mut Root, provider_id: &str, model_id: &str) {
    let existing = root
        .app
        .models
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .and_then(|p| profile_for(p, model_id))
        .cloned();
    root.ui.model_profile_form = Some(ModelProfileForm::from_existing(
        provider_id.to_owned(),
        model_id.to_owned(),
        existing.as_ref(),
    ));
}

pub(super) fn close_profile_editor(root: &mut Root) {
    root.ui.model_profile_form = None;
}

pub(super) fn copy_as_standalone_provider(root: &mut Root, provider_id: &str, model_id: &str) {
    let Some(prov) = root
        .app
        .models
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .cloned()
    else {
        return;
    };
    let profile = profile_for(&prov, model_id);
    let dialect = profile
        .and_then(|pf| pf.dialect_override)
        .map(|d| match d {
            ProviderDialect::OpenAiCompatible => StoredProviderDialect::OpenAiCompatible,
            ProviderDialect::DeepSeek => StoredProviderDialect::DeepSeek,
            ProviderDialect::OpenAiResponses => StoredProviderDialect::OpenAiResponses,
        })
        .unwrap_or_else(|| prov.dialect.clone());
    let base_url = profile
        .and_then(|pf| pf.override_base_url.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| prov.base_url.clone());
    let form = ProviderForm {
        original: None,
        name: TextEdit::new(format!("{} · {}", prov.name, model_id)),
        base_url: TextEdit::new(base_url),
        models: TextEdit::new(model_id),
        default_model: TextEdit::new(model_id),
        kind: ModelProviderKind::Llm,
        dialect,
        auth_mode: profile.and_then(|pf| pf.auth_mode).unwrap_or(prov.auth_mode),
        supports_vision: profile
            .and_then(|pf| pf.supports_vision)
            .unwrap_or(prov.supports_vision),
        supports_reasoning: profile
            .and_then(|pf| pf.supports_reasoning)
            .unwrap_or(prov.supports_reasoning),
        enabled: profile.is_none_or(|pf| pf.enabled),
        ..Default::default()
    };
    close_profile_editor(root);
    replace_form(root, form);
    root.ui.settings.provider_open = true;
}

pub(super) fn model_rows_for_provider(root: &Root, p: &ModelProviderView) -> El {
    if p.kind != ModelProviderKind::Llm {
        return col();
    }
    let mut ids: Vec<String> = model_ids(p).map(str::to_owned).collect();
    for pf in &p.model_profiles {
        if !ids.iter().any(|existing| existing == &pf.model_id) {
            ids.push(pf.model_id.clone());
        }
    }
    if ids.is_empty() {
        return col();
    }
    let t = tokens::tokens();
    let mut wrap = col()
        .key(format!("provider-models-{}", p.id))
        .w_full()
        .gap(tokens::S1)
        .pt(tokens::S1);
    for model_id in ids {
        let profile = profile_for(p, &model_id);
        let expanded = root
            .ui
            .model_profile_form
            .as_ref()
            .is_some_and(|f| f.provider_id == p.id && f.model_id == model_id);
        let enabled = effective_enabled(p, &model_id);
        let vision = effective_supports_vision(p, &model_id);
        let has_override = profile.is_some();
        let pid = p.id.clone();
        let mid = model_id.clone();
        let pid_copy = p.id.clone();
        let mid_copy = model_id.clone();
        let mut tags = Vec::new();
        if !enabled {
            tags.push("已停用");
        }
        if vision {
            tags.push("图片");
        }
        if profile.and_then(|pf| pf.supports_documents) == Some(true) {
            tags.push("文档(占位)");
        }
        if profile.is_some_and(|pf| pf.override_base_url.is_some()) {
            tags.push("独立地址");
        }
        if profile.is_some_and(|pf| pf.has_override_api_key) {
            tags.push("独立密钥");
        }
        if has_override && tags.is_empty() {
            tags.push("已自定义");
        }
        let summary = if tags.is_empty() {
            "继承供应商".to_owned()
        } else {
            tags.join(" · ")
        };
        let header = row()
            .key(format!("model-row-{}-{model_id}", p.id))
            .w_full()
            .items_center()
            .gap(tokens::S2)
            .px(tokens::S2)
            .py(4.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .child(
                col()
                    .min_w(0.0)
                    .grow(1.0)
                    .child(text(model_id.clone()).font(tokens::mono()).color(t.text).truncate())
                    .child(hint(&summary)),
            )
            .child(
                button("复制为独立供应商", Tone::Ghost, move |r| {
                    copy_as_standalone_provider(r, &pid_copy, &mid_copy);
                })
                .key(format!("model-copy-{}-{model_id}", p.id)),
            )
            .child(
                button(
                    if expanded { "收起" } else { "独立配置" },
                    Tone::Secondary,
                    move |r| {
                        if expanded {
                            close_profile_editor(r);
                        } else {
                            open_profile_editor(r, &pid, &mid);
                        }
                    },
                )
                .key(format!("model-config-{}-{model_id}", p.id)),
            );
        wrap = wrap.child(header);
        if expanded && let Some(form) = &root.ui.model_profile_form {
            wrap = wrap.child(profile_editor_with_prefix(root, form, "provider-profile"));
        }
    }
    wrap
}

fn base_url_changed(form: &ModelProfileForm) -> bool {
    let old_norm = form
        .original_base_url
        .as_deref()
        .map(openo1_protocol::normalize_provider_base_url)
        .filter(|s| !s.is_empty());
    let next_norm = {
        let trimmed = form.override_base_url.text.trim();
        (!trimmed.is_empty()).then(|| openo1_protocol::normalize_provider_base_url(trimmed))
    };
    old_norm != next_norm
}

pub(super) fn headers_edited(form: &ModelProfileForm) -> bool {
    form.override_extra_headers.text.trim() != form.original_headers_text.trim()
}

pub(super) fn parse_extra_headers(raw: &str) -> Result<BTreeMap<String, String>, &'static str> {
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, val)) = trimmed.split_once(':') else {
            return Err("自定义请求头格式错误，请按每行 Key: Value 填写。");
        };
        let key = name.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("自定义请求头名称无效（仅支持 ASCII 字母、数字、-、_、.）。");
        }
        map.insert(key.to_owned(), val.trim().to_owned());
    }
    Ok(map)
}

pub(super) fn profile_problem(form: &ModelProfileForm) -> Option<&'static str> {
    if form.key_removal == KeyRemoval::Confirm {
        return Some("请先确认是否清除独立密钥。");
    }
    if !form.clear_headers_override
        && !form.inherit_headers_override
        && let Err(msg) = parse_extra_headers(&form.override_extra_headers.text)
    {
        return Some(msg);
    }
    if base_url_changed(form) {
        if form.had_override_api_key
            && form.key_removal != KeyRemoval::Clear
            && form.override_api_key.text.trim().is_empty()
        {
            return Some("独立地址已变更。请重新填写独立密钥，或点击「清除独立密钥」。");
        }
        if form.had_non_empty_headers
            && !form.clear_headers_override
            && !form.inherit_headers_override
            && !headers_edited(form)
        {
            return Some("独立地址已变更。请勾选清除/恢复继承或重新填写自定义请求头以防泄漏。");
        }
    }
    None
}

pub(super) fn profile_editor_with_prefix(
    root: &Root,
    form: &ModelProfileForm,
    key_prefix: &str,
) -> El {
    let t = tokens::tokens();
    let busy = !ready(root) || root.app.panel_write_pending(&PanelWrite::ModelProfile);
    let url_changed = base_url_changed(form);
    let pid = form.provider_id.clone();
    let mid = form.model_id.clone();
    let pid_del = pid.clone();
    let mid_del = mid.clone();

    let mut panel = col()
        .key(format!("{key_prefix}-editor-{pid}-{mid}"))
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator);

    // 1. Capabilities + enabled
    let caps = actions()
        .child(chip(
            if form.enabled { "已启用" } else { "已停用" },
            form.enabled,
            |r| {
                if let Some(f) = &mut r.ui.model_profile_form {
                    f.enabled = !f.enabled;
                }
            },
        ))
        .child(tri_bool_chip("图片输入", form.supports_vision, |f| &mut f.supports_vision))
        .child(tri_bool_chip(
            "文档(占位)",
            form.supports_documents,
            |f| &mut f.supports_documents,
        ))
        .child(tri_bool_chip("思考参数", form.supports_reasoning, |f| &mut f.supports_reasoning))
        .child(tri_bool_chip(
            "tool角色图片",
            form.supports_tool_role_images,
            |f| &mut f.supports_tool_role_images,
        ));
    panel = panel
        .child(hint("能力覆盖（点击切换：继承 → 开启 → 关闭；文档原生透传本轮仅留占位字段）"))
        .child(caps);

    // 2. Dialect & replay & temperature & output field
    let mut dialects = actions().child(hint("协议覆盖"));
    for (label, val) in [
        ("继承", None),
        ("OpenAI 兼容", Some(ProviderDialect::OpenAiCompatible)),
        ("OpenAI Responses", Some(ProviderDialect::OpenAiResponses)),
        ("DeepSeek", Some(ProviderDialect::DeepSeek)),
    ] {
        dialects = dialects.child(chip(label, form.dialect_override == val, move |r| {
            if let Some(f) = &mut r.ui.model_profile_form {
                f.dialect_override = val;
            }
        }));
    }
    let mut replays = actions().child(hint("思考回放"));
    for (label, val) in [
        ("自动", ReasoningReplayMode::Auto),
        ("不回放", ReasoningReplayMode::Omit),
        ("当前回合", ReasoningReplayMode::Active),
        ("工具历史", ReasoningReplayMode::ToolHistory),
    ] {
        replays = replays.child(chip(label, form.reasoning_replay_mode == val, move |r| {
            if let Some(f) = &mut r.ui.model_profile_form {
                f.reasoning_replay_mode = val;
            }
        }));
    }
    let mut temps = actions().child(hint("温度策略"));
    for (label, val) in [
        ("自动", TemperaturePolicy::Auto),
        ("始终允许", TemperaturePolicy::Always),
        ("禁用", TemperaturePolicy::Never),
        ("仅关闭思考时", TemperaturePolicy::WhenOff),
        ("默认或关闭思考", TemperaturePolicy::WhenOffOrDefault),
    ] {
        temps = temps.child(chip(label, form.temperature_policy == val, move |r| {
            if let Some(f) = &mut r.ui.model_profile_form {
                f.temperature_policy = val;
            }
        }));
    }
    let mut out_fields = actions().child(hint("输出上限字段"));
    for (label, val) in [
        ("自动", OutputTokenField::Auto),
        ("max_tokens", OutputTokenField::MaxTokens),
        ("max_completion_tokens", OutputTokenField::MaxCompletionTokens),
        ("max_output_tokens", OutputTokenField::MaxOutputTokens),
    ] {
        out_fields = out_fields.child(chip(label, form.output_token_field == val, move |r| {
            if let Some(f) = &mut r.ui.model_profile_form {
                f.output_token_field = val;
            }
        }));
    }
    panel = panel
        .child(dialects)
        .child(replays)
        .child(temps)
        .child(out_fields);

    // 3. Independent endpoint, auth mode & key
    let mut auths = actions().child(hint("鉴权方式"));
    for (label, val) in [
        ("继承", None),
        ("Bearer", Some(AuthMode::Bearer)),
        ("x-api-key", Some(AuthMode::XApiKey)),
        ("api-key", Some(AuthMode::ApiKeyHeader)),
        ("Query", Some(AuthMode::QueryParam)),
        ("无鉴权", Some(AuthMode::None)),
    ] {
        auths = auths.child(chip(label, form.auth_mode == val, move |r| {
            if let Some(f) = &mut r.ui.model_profile_form {
                f.auth_mode = val;
            }
        }));
    }
    panel = panel
        .child(auths)
        .child(profile_input(
            &format!("{key_prefix}-override-url"),
            "独立 Base URL（留空继承供应商）",
            &form.override_base_url,
            |f| &mut f.override_base_url,
        ))
        .child(
            profile_input(
                &format!("{key_prefix}-override-key"),
                if form.had_override_api_key && !url_changed {
                    "独立 API 密钥（留空保留现有）"
                } else {
                    "独立 API 密钥（仅写入）"
                },
                &form.override_api_key,
                |f| &mut f.override_api_key,
            )
            .secure(),
        );
    if form.had_override_api_key {
        let current = form.key_removal;
        let row_btns = match current {
            KeyRemoval::Keep => actions().child(button("清除独立密钥", Tone::Ghost, |r| {
                if let Some(f) = &mut r.ui.model_profile_form {
                    f.override_api_key = TextEdit::new("");
                    f.key_removal = KeyRemoval::Confirm;
                }
            })),
            KeyRemoval::Confirm => actions()
                .child(button("取消", Tone::Ghost, |r| {
                    if let Some(f) = &mut r.ui.model_profile_form {
                        f.key_removal = KeyRemoval::Keep;
                    }
                }))
                .child(button("确认清除", Tone::Danger, |r| {
                    if let Some(f) = &mut r.ui.model_profile_form {
                        f.key_removal = KeyRemoval::Clear;
                    }
                })),
            KeyRemoval::Clear => actions().child(hint("保存后将清除独立密钥。")).child(
                button("撤销", Tone::Ghost, |r| {
                    if let Some(f) = &mut r.ui.model_profile_form {
                        f.key_removal = KeyRemoval::Keep;
                    }
                }),
            ),
        };
        panel = panel.child(row_btns);
    }
    let mut header_controls = actions().child(chip(
        "恢复继承供应商请求头",
        form.inherit_headers_override,
        |r| {
            if let Some(f) = &mut r.ui.model_profile_form {
                f.inherit_headers_override = !f.inherit_headers_override;
                if f.inherit_headers_override {
                    f.clear_headers_override = false;
                }
            }
        },
    ));
    if url_changed && form.had_non_empty_headers {
        header_controls = header_controls.child(chip(
            "清除旧自定义请求头（防泄漏）",
            form.clear_headers_override,
            |r| {
                if let Some(f) = &mut r.ui.model_profile_form {
                    f.clear_headers_override = !f.clear_headers_override;
                    if f.clear_headers_override {
                        f.inherit_headers_override = false;
                    }
                }
            },
        ));
    }
    panel = panel.child(header_controls);
    if !form.inherit_headers_override && !form.clear_headers_override {
        panel = panel.child(
            text_input(&form.override_extra_headers, tokens::mono())
                .key(format!("profile-{key_prefix}-override-headers"))
                .label("独立请求头（每行 Key: Value，勿填密钥）")
                .placeholder("独立请求头（每行 Key: Value，留空不设额外头）", t.text_tertiary)
                .color(t.text)
                .min_h(56.0)
                .w_full()
                .min_w(0.0)
                .px(tokens::S3)
                .py(tokens::S2)
                .radius(tokens::RADIUS_MD)
                .fill(t.bg)
                .border(1.0, t.separator)
                .on_edit_opt(|r: &mut Root| {
                    r.ui.model_profile_form
                        .as_mut()
                        .map(|f| &mut f.override_extra_headers)
                }),
        );
    }
    if let Some(msg) = profile_problem(form) {
        panel = panel.child(hint(msg).role("status").color(t.warn));
    }

    let has_existing = root
        .app
        .models
        .providers
        .iter()
        .find(|p| p.id == pid)
        .and_then(|p| profile_for(p, &mid))
        .is_some();

    let mut footer = actions().w_full();
    if has_existing {
        footer = footer.child(
            button("恢复继承默认", Tone::Danger, move |r| {
                if ready(r) {
                    adapter::dispatch(
                        r,
                        Command::DeleteModelProfile {
                            provider_id: pid_del.clone(),
                            model_id: mid_del.clone(),
                        },
                    );
                }
            })
            .disabled(busy),
        );
    }
    let problem = profile_problem(form).is_some();
    panel.child(
        footer
            .child(el().grow(1.0))
            .child(button("取消", Tone::Ghost, close_profile_editor))
            .child(
                button("保存模型配置", Tone::Primary, |r| {
                    submit_profile(r);
                })
                .key(format!("{key_prefix}-save"))
                .disabled(busy || problem),
            ),
    )
}

fn tri_bool_chip(
    label: &'static str,
    val: Option<bool>,
    select: fn(&mut ModelProfileForm) -> &mut Option<bool>,
) -> El {
    let text_label = match val {
        None => format!("{label}: 继承"),
        Some(true) => format!("{label}: 开"),
        Some(false) => format!("{label}: 关"),
    };
    chip(&text_label, val == Some(true), move |r| {
        if let Some(f) = &mut r.ui.model_profile_form {
            let slot = select(f);
            *slot = match *slot {
                None => Some(true),
                Some(true) => Some(false),
                Some(false) => None,
            };
        }
    })
}

fn profile_input(
    key: &str,
    label: &str,
    value: &TextEdit,
    select: fn(&mut ModelProfileForm) -> &mut TextEdit,
) -> El {
    let t = tokens::tokens();
    text_input(value, tokens::body())
        .single_line()
        .key(format!("profile-{key}"))
        .label(label)
        .placeholder(label, t.text_tertiary)
        .color(t.text)
        .h(34.0)
        .w_full()
        .min_w(0.0)
        .px(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.bg)
        .border(1.0, t.separator)
        .on_edit_opt(move |r: &mut Root| r.ui.model_profile_form.as_mut().map(select))
}

fn submit_profile(root: &mut Root) {
    let Some(form) = root.ui.model_profile_form.as_ref() else {
        return;
    };
    if form.override_base_url.is_composing()
        || form.override_api_key.is_composing()
        || form.override_extra_headers.is_composing()
    {
        root.app.toast(ToastKind::Info, "请先确认输入法中的文字");
        return;
    }
    if let Some(msg) = profile_problem(form) {
        root.app.toast(ToastKind::Warning, msg);
        return;
    }
    let trimmed_url = form.override_base_url.text.trim();
    let override_base_url = Some(if trimmed_url.is_empty() {
        None
    } else {
        Some(openo1_protocol::normalize_provider_base_url(trimmed_url))
    });
    let key = form.override_api_key.text.trim();
    let override_api_key = if form.key_removal == KeyRemoval::Clear {
        Some(String::new())
    } else {
        (!key.is_empty()).then(|| key.to_owned())
    };
    let override_extra_headers = if form.clear_headers_override {
        Some(Some(BTreeMap::new()))
    } else if form.inherit_headers_override {
        Some(None)
    } else if headers_edited(form) {
        match parse_extra_headers(&form.override_extra_headers.text) {
            Ok(map) => Some(Some(map)),
            Err(msg) => {
                root.app.toast(ToastKind::Warning, msg);
                return;
            }
        }
    } else {
        None
    };
    let req = UpsertModelProfile {
        display_name: None,
        override_base_url,
        override_api_key,
        override_extra_headers,
        auth_mode: Some(form.auth_mode),
        dialect_override: Some(form.dialect_override),
        reasoning_replay_mode: Some(form.reasoning_replay_mode),
        temperature_policy: Some(form.temperature_policy),
        output_token_field: Some(form.output_token_field),
        supports_vision: Some(form.supports_vision),
        supports_documents: Some(form.supports_documents),
        supports_reasoning: Some(form.supports_reasoning),
        supports_tool_role_images: Some(form.supports_tool_role_images),
        enabled: Some(form.enabled),
    };
    let provider_id = form.provider_id.clone();
    let model_id = form.model_id.clone();
    adapter::dispatch(
        root,
        Command::UpsertModelProfile {
            provider_id,
            model_id,
            req,
        },
    );
}
