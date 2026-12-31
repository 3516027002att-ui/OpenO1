//! Credentials and provider-specific controls. Never copy saved credentials
//! into a new endpoint, even if submission bypasses the button's disabled state.

use super::{
    KeyRemoval, ModelProviderKind, ProviderForm, StoredProviderDialect, Tone, actions, active_form,
    button, chip, hint, provider_field, ready,
};
use crate::ui::tokens;
use rune::{El, TextEdit, col};
use serde_json::Value;

pub(super) fn is_custom_search(form: &ProviderForm) -> bool {
    form.kind == ModelProviderKind::Search && form.dialect == StoredProviderDialect::CustomHttp
}

pub(super) const KEENABLE_DEFAULT_BASE_URL: &str = "https://api.keenable.ai";

pub(super) fn is_keenable_search(form: &ProviderForm) -> bool {
    form.kind == ModelProviderKind::Search && form.dialect == StoredProviderDialect::Keenable
}

pub(super) fn effective_base_url(form: &ProviderForm) -> &str {
    let trimmed = form.base_url.text.trim();
    if trimmed.is_empty() && is_keenable_search(form) {
        KEENABLE_DEFAULT_BASE_URL
    } else {
        trimmed
    }
}

pub(super) fn keenable_notice() -> El {
    hint("留空 API 密钥时，将按顺序使用免费公共搜索兜底链（Keenable Public → Exa Hosted MCP → DuckDuckGo HTML）。Keenable Public 与 Exa Hosted MCP 均无零数据留存（ZDR）保证，且会按 IP 记录或限流查询词；可在上方「允许免 Key 公共搜索兜底」开关一键关闭。Keenable 默认启用 realtime 模式并禁用卡片生成（disable_cards=true）。")
}

fn changing_address(form: &ProviderForm) -> bool {
    form.original
        .as_ref()
        .is_some_and(|p| p.base_url != effective_base_url(form))
}

fn dropping_headers(form: &ProviderForm) -> bool {
    changing_address(form)
        && form
            .original
            .as_ref()
            .is_some_and(|p| !p.extra_headers.is_empty())
}

pub(super) fn provider_problem(form: &ProviderForm) -> Option<&'static str> {
    if form.key_removal == KeyRemoval::Confirm {
        return Some("请先确认是否清除密钥。");
    }
    if changing_address(form)
        && form.original.as_ref().is_some_and(|p| p.has_api_key)
        && form.key_removal != KeyRemoval::Clear
        && form.key.text.trim().is_empty()
    {
        return Some("接口地址已更改。请填写新密钥，或明确清除旧密钥。");
    }
    if dropping_headers(form) && form.drop_headers_for.as_deref() != Some(effective_base_url(form))
    {
        return Some("请确认移除旧接口的额外请求头。");
    }
    if form.original.is_none()
        && form.kind == ModelProviderKind::Llm
        && form.default_model.text.trim().is_empty()
        && !form
            .models
            .text
            .split([',', '，'])
            .any(|s| !s.trim().is_empty())
    {
        return Some("请填写至少一个模型 ID，或在供应商选项中指定默认模型。");
    }
    if is_custom_search(form) {
        if form.search_post && form.query_param.text.trim() == "max_results" {
            return Some("POST 会自动携带 max_results，请使用其他查询字段。");
        }
        if form
            .original
            .as_ref()
            .is_some_and(|p| !p.search_config.is_object() && !p.search_config.is_null())
        {
            return Some("现有搜索配置格式无法编辑。请保留原记录并新建供应商。");
        }
    }
    None
}

pub(super) fn provider_credentials(form: &ProviderForm, generation: u64) -> El {
    let has_key = form.original.as_ref().is_some_and(|p| p.has_api_key);
    let mut panel = col().w_full().gap(tokens::S2);
    if form.key_removal == KeyRemoval::Keep {
        let prompt = if !has_key {
            "API 密钥（仅写入）"
        } else if changing_address(form) {
            "新地址的 API 密钥"
        } else {
            "API 密钥（留空保留现有密钥）"
        };
        panel = panel
            .child(provider_field(generation, "key", prompt, &form.key, |f| &mut f.key).secure());
    }
    if has_key && form.key.text.trim().is_empty() {
        let current = form.key_removal;
        let change = move |target| {
            move |r: &mut crate::ui::Root| {
                if ready(r)
                    && let Some(f) = active_form(r, generation)
                    && f.key_removal == current
                    && f.key.text.trim().is_empty()
                    && !f.key.is_composing()
                    && f.original.as_ref().is_some_and(|p| p.has_api_key)
                {
                    f.key = TextEdit::new("");
                    f.key_removal = target;
                    r.ui.provider_form_generation = generation.wrapping_add(1);
                }
            }
        };
        let buttons = match current {
            KeyRemoval::Keep => actions().child(
                button("清除密钥", Tone::Ghost, change(KeyRemoval::Confirm))
                    .key("provider-clear-key"),
            ),
            KeyRemoval::Confirm => actions()
                .child(button("取消", Tone::Ghost, change(KeyRemoval::Keep)))
                .child(
                    button("确认清除", Tone::Danger, change(KeyRemoval::Clear))
                        .key("provider-confirm-clear-key"),
                ),
            KeyRemoval::Clear => actions().child(hint("保存后将清除现有密钥。")).child(
                button("撤销", Tone::Ghost, change(KeyRemoval::Keep))
                    .key("provider-undo-clear-key"),
            ),
        };
        panel = panel.child(buttons);
    }
    if dropping_headers(form) {
        let address = effective_base_url(form).to_owned();
        let confirmed = form.drop_headers_for.as_ref() == Some(&address);
        panel = panel.child(
            actions().child(
                chip("移除旧接口的额外请求头", confirmed, move |r| {
                    if ready(r)
                        && let Some(f) = active_form(r, generation)
                        && dropping_headers(f)
                        && effective_base_url(f) == address
                    {
                        f.drop_headers_for = (!confirmed).then(|| address.clone());
                    }
                })
                .key("provider-drop-headers"),
            ),
        );
    }
    panel
}

pub(super) fn custom_search(form: &ProviderForm, generation: u64) -> El {
    let mut methods = actions().role("radiogroup").label("请求方式");
    for (label, post) in [("GET", false), ("POST", true)] {
        methods = methods.child(
            chip(label, form.search_post == post, move |r| {
                if let Some(f) = active_form(r, generation)
                    && is_custom_search(f)
                {
                    f.search_post = post;
                }
            })
            .role("radio")
            .key(format!("provider-method-{label}")),
        );
    }
    let detail = if form.search_post {
        "查询字段写入 JSON 请求体，同时发送 max_results。"
    } else {
        "查询字段附加到接口地址的查询参数中。"
    };
    col()
        .key("provider-custom-search")
        .w_full()
        .gap(tokens::S2)
        .child(methods)
        .child(hint(detail))
        .child(hint("查询字段"))
        .child(provider_field(
            generation,
            "query-param",
            "默认 q",
            &form.query_param,
            |f| &mut f.query_param,
        ))
        .child(hint("结果数组字段"))
        .child(provider_field(
            generation,
            "results-field",
            "默认 results",
            &form.results_field,
            |f| &mut f.results_field,
        ))
        .child(hint(
            "读取 JSON 顶层数组字段。每条结果需含 url 或 link，标题可用 title。",
        ))
}

pub(super) fn search_config(form: &ProviderForm) -> Value {
    let mut config = form
        .original
        .as_ref()
        .map_or_else(|| serde_json::json!({}), |p| p.search_config.clone());
    if is_custom_search(form) {
        let query = form.query_param.text.trim();
        let results = form.results_field.text.trim();
        config["method"] = Value::from(if form.search_post { "POST" } else { "GET" });
        config["query_param"] = Value::from(if query.is_empty() { "q" } else { query });
        config["results_field"] = Value::from(if results.is_empty() {
            "results"
        } else {
            results
        });
    }
    config
}
