//! Attachments, model choice and reasoning effort use the same anchors at all widths.
use super::{INPUT, online, posting};
use crate::api::dto::{ModelProviderKind, ModelProviderView, PutModelBindingsRequest};
use crate::app::model_choice::model_ids;
use crate::app::panels::{PanelRead, PanelWrite};
use crate::app::{Command, Screen, ToastKind};
use crate::ui::picker::{self, heading};
use crate::ui::{Root, adapter, icons, motion, shell, tokens, widgets};
use rune::{Align, El, ScrollSpec, Side, Tx, col, row, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Menu {
    Add,
    Model,
    Effort,
}

impl Menu {
    fn key(self) -> &'static str {
        match self {
            Self::Add => "composer-attach",
            Self::Model => "composer-model",
            Self::Effort => "composer-effort",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Add => "添加文件或截图",
            Self::Model => "Chat 默认模型",
            Self::Effort => "思考强度",
        }
    }
}

fn live_model(root: &Root) -> Option<&str> {
    root
        .app
        .visible_live()
        .filter(|live| live.active)
        .and_then(|live| live.model.as_deref())
        .filter(|m| !m.trim().is_empty())
}

pub(super) fn model_label(root: &Root) -> &str {
    if let Some(model) = live_model(root) {
        return model;
    }
    let models = &root.app.models;
    if let Some(choice) = models.chat_choice() {
        return choice.id;
    }
    if models.bindings_ready && models.providers.iter().any(available) {
        "自动选择"
    } else {
        "选择模型"
    }
}

pub(super) fn effort_label(root: &Root) -> &'static str {
    let app = &root.app;
    let Some(choice) = app.models.chat_choice() else {
        return "思考强度";
    };
    let raw = app.effective_chat_effort();
    match choice.capabilities().normalize(raw) {
        None if raw.is_some() => "默认(回退)",
        None => "思考强度",
        Some(crate::api::dto::ReasoningEffort::Off) => "关闭思考",
        Some(value) => super::effort_name(value),
    }
}

pub(super) fn trigger(root: &Root, menu: Menu, label: Option<&str>, max: f32) -> El {
    let open = root.ui.compose.menu == Some(menu);
    let help = match (menu, label) {
        (Menu::Model, Some(model)) => match (live_model(root), root.app.models.chat_choice()) {
            (Some(active), Some(default)) if active != default.id => {
                format!("本轮模型 · {active}\nChat 默认模型 · {} · {}", default.provider.name, default.id)
            }
            (Some(active), _) => format!("本轮模型 · {active}"),
            (None, Some(current)) => format!("Chat 默认模型 · {} · {model}", current.provider.name),
            (None, None) => format!("Chat 默认模型 · {model}"),
        },
        (Menu::Effort, _) => {
            let current = effort_label(root);
            if current == menu.title() {
                current.to_owned()
            } else {
                format!("{} · {current}", menu.title())
            }
        }
        (_, Some(label)) if label != menu.title() => format!("{} · {label}", menu.title()),
        _ => menu.title().to_owned(),
    };
    picker::trigger(
        menu.key(),
        label,
        if menu == Menu::Add {
            "plus"
        } else {
            "sliders-horizontal"
        },
        help,
        max,
        open.then_some("composer-menu"),
        move |root| {
            root.ui.compose.menu = (root.ui.compose.menu != Some(menu)).then_some(menu);
        },
    )
}

pub(super) fn popup(root: &Root, menu: Menu) -> El {
    let t = tokens::tokens();
    let mut popup = col()
        .key("composer-menu")
        .role("menu")
        .label(menu.title())
        .anchored_fit(
            menu.key(),
            Side::Top,
            if menu != Menu::Effort {
                Align::Start
            } else {
                Align::End
            },
            8.0,
        )
        .anchored_in("stage")
        .w(if menu == Menu::Model { 266.0 } else { 226.0 })
        .max_h(316.0)
        .min_h(0.0)
        .padding(6.0)
        .radius(14.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .focus_return(menu.key())
        .modal(true, |root: &mut Root| {
            root.ui.compose.dismiss();
        });
    if !tokens::display_preferences().reduced_transparency() {
        popup = popup.shadow(5.0, 20.0, t.text.alpha(0.10));
    }
    let list = col()
        .key(format!("composer-options-{menu:?}"))
        .w_full()
        .min_h(0.0)
        .shrink()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .gap(1.0)
        .focus_group()
        .no_focus_follows();
    let list = match menu {
        Menu::Add => attachments(root, list),
        Menu::Model => models(root, list),
        Menu::Effort => effort(root, list),
    };
    motion::popover(popup.child(list))
}

fn entry(
    label: &str,
    index: usize,
    selected: Option<bool>,
    action: impl Fn(&mut Root, &mut Tx) + 'static,
) -> El {
    picker::entry(
        format!("composer-choice-{index}"),
        label,
        index,
        selected,
        move |root, tx| {
            root.ui.compose.dismiss();
            tx.focus(INPUT, false);
            action(root, tx);
        },
    )
}

fn attachments(root: &Root, list: El) -> El {
    let t = tokens::tokens();
    let file = row()
        .key("composer-choose-files")
        .role("menuitem")
        .label("添加文件")
        .focusable(true)
        .focus_highlight(t.text.alpha(0.07))
        .min_h(34.0)
        .w_full()
        .px(9.0)
        .gap(8.0)
        .items_center()
        .radius(tokens::RADIUS_SM)
        .press(t.press_overlay)
        .child(icons::icon("paperclip", 16.0, t.text_secondary))
        .child(text("添加文件").font(tokens::body()).color(t.text))
        .on_press(choose_files);
    let capture = row()
        .key("composer-capture")
        .role("menuitem")
        .label("截图")
        .focusable(true)
        .focus_highlight(t.text.alpha(0.07))
        .min_h(34.0)
        .w_full()
        .px(9.0)
        .gap(8.0)
        .items_center()
        .radius(tokens::RADIUS_SM)
        .press(t.press_overlay)
        .child(icons::icon("capture", 16.0, t.text_secondary))
        .child(
            text(if root.app.capture_pending {
                "正在截屏"
            } else {
                "截图"
            })
            .font(tokens::body())
            .color(t.text)
            .grow(1.0),
        )
        .child(widgets::caption(tokens::SCREENSHOT_ACCELERATOR))
        .disabled(!online(root) || root.app.capture_pending)
        .on_press(|root: &mut Root| {
            if online(root) && !root.app.capture_pending {
                root.ui.compose.dismiss();
                root.ui.screenshot_menu_open = true;
            }
        });
    let mut list = list
        .child(motion::popover_item(file, 0))
        .child(motion::popover_item(capture, 1));
    if !online(root) {
        list = list.child(heading("连接后会上传暂存的文件，届时也可以截图。"));
    }
    list
}

fn choose_files(root: &mut Root, tx: &mut Tx) {
    root.ui.compose.dismiss();
    let options = rune::FileDialogOptions {
        title: "选择附件".into(),
        ..Default::default()
    };
    let selection = root.app.chat.generation;
    let project = root.app.nav.project_id.clone();
    let service = root.app.conn.daemon_generation;
    tx.open_files(options, move |root: &mut Root, result, tx| match result {
        Ok(Some(paths))
            if root.app.chat.generation == selection
                && root.app.nav.project_id == project
                && service == root.app.conn.daemon_generation
                && root.app.nav.screen == Screen::Chat =>
        {
            adapter::attach_files(root, &paths);
            tx.focus(INPUT, false);
        }
        Ok(Some(_)) => root.app.toast(
            ToastKind::Warning,
            "已切换对话或连接，请在目标对话中重新选择文件",
        ),
        Err(error) => root
            .app
            .toast(ToastKind::Warning, format!("无法打开文件选择器。{error}")),
        Ok(None) => {}
    });
}

fn effort(root: &Root, mut list: El) -> El {
    let app = &root.app;
    let Some(choice) = app.models.chat_choice() else {
        return list.child(heading(if app.models.loading {
            "正在读取模型…"
        } else if !online(root) {
            "连接本机服务后可查看思考强度。"
        } else {
            "请先选择语言模型。"
        }));
    };
    let caps = choice.capabilities();
    if caps.efforts.is_empty() {
        return list.child(heading("此接口未开放强度设置。"));
    }
    let session = app.active_chat().and_then(|chat| chat.reasoning_effort);
    let model_key = app.chat_model_key();
    let per_model_mem = model_key
        .as_deref()
        .and_then(|k| app.prefs.chat_reasoning_effort_by_model.get(k).copied());
    let binding_default = choice.binding.and_then(|b| b.reasoning_effort);
    let raw_effective = app.effective_chat_effort();
    let current = caps.normalize(raw_effective);
    let fell_back = raw_effective.is_some() && current.is_none();
    let source = if fell_back {
        if app.composer.effort.is_some() {
            "当前输入不受支持"
        } else if session.is_some() && caps.normalize(session).is_none() {
            "会话设置不受支持"
        } else if per_model_mem.is_some() || app.prefs.display.chat_reasoning_effort.is_some() {
            "已记忆项不受支持"
        } else {
            "角色默认不受支持"
        }
    } else if app.composer.effort.is_some() {
        "当前输入"
    } else if session.is_some() && caps.normalize(session).is_some() {
        "沿用会话"
    } else if per_model_mem.is_some() && caps.normalize(per_model_mem).is_some() {
        "已记忆（此模型）"
    } else if app.prefs.display.chat_reasoning_effort.is_some()
        && caps.normalize(app.prefs.display.chat_reasoning_effort).is_some()
    {
        "已记忆（默认）"
    } else if binding_default.is_some() && caps.normalize(binding_default).is_some() {
        "沿用角色"
    } else {
        "模型默认"
    };
    let default_label = if let Some(v) = current {
        if session.is_some() && app.composer.effort.is_none() {
            format!("清除记忆（此会话仍沿用 {}）", super::effort_name(v))
        } else {
            format!("模型默认（生效：{source} · {}）", super::effort_name(v))
        }
    } else if fell_back {
        format!("模型默认（{source}，已回退）")
    } else {
        "模型默认".to_owned()
    };
    let reset_active = current.is_none();
    list = list.child(heading("思考强度")).child(entry(
        &default_label,
        0,
        Some(reset_active),
        move |r, _| {
            if r.app.composer.branch_from.is_none() {
                r.app.composer.effort = None;
                if !r.app.prefs.display_loading {
                    r.app.remember_chat_effort(None);
                    adapter::display::save(r);
                    adapter::display::save_effort_memory(r);
                }
            }
        },
    ));
    for (index, &value) in caps.efforts.iter().enumerate() {
        let label = format!("{}  ·  {}", super::effort_name(value), value.as_str());
        list = list.child(entry(
            &label,
            index + 1,
            Some(current == Some(value)),
            move |r, _| {
                if r.app.composer.branch_from.is_none()
                    && r.app.models.chat_effort(Some(value)) == Some(value)
                {
                    r.app.composer.effort = Some(value);
                    if !r.app.prefs.display_loading {
                        r.app.remember_chat_effort(Some(value));
                        adapter::display::save(r);
                        adapter::display::save_effort_memory(r);
                    }
                }
            },
        ));
    }
    list
}

fn available(p: &ModelProviderView) -> bool {
    p.enabled && p.kind == ModelProviderKind::Llm && model_ids(p).next().is_some()
}

fn may_change(root: &Root) -> bool {
    let app = &root.app;
    online(root)
        && !posting(root)
        && !app.panel_write_pending(&PanelWrite::Binding)
        && app.models.bindings_ready
        && !app.models.loading
        && app.models.error.is_none()
        && !app.models.provider_write_pending
        && !root.ui.settings.advanced
}

fn models(root: &Root, mut list: El) -> El {
    let app = &root.app;
    let mut count = 0;
    let current = app.models.chat_choice();
    if !online(root) {
        list = list.child(heading("重新连接后可以选择模型。"));
    } else if app.models.loading || app.panel_read_pending(&PanelRead::Bindings) {
        list = list.child(heading("正在读取模型…"));
    } else if let Some(error) = app.models.error.as_deref() {
        list = list.child(heading(error));
    } else if !app.models.bindings_ready {
        list = list.child(heading("未能读取模型绑定，请刷新后重试。"));
    } else if root.ui.settings.advanced {
        list = list.child(heading("请在模型页完成高级设置后再切换默认模型。"));
    } else if posting(root) {
        list = list.child(heading("本条消息发送完成后可切换模型。"));
    } else {
        for provider in app.models.providers.iter().filter(|p| available(p)) {
            list = list.child(heading(&provider.name));
            for model in model_ids(provider) {
                let selected =
                    current.is_some_and(|b| b.provider.id == provider.id && b.id == model);
                let pid = provider.id.clone();
                let mid = model.to_owned();
                let item = entry(model, count, Some(selected), move |r, _| {
                    if !selected {
                        bind_model(r, &pid, &mid);
                    }
                })
                .disabled(!may_change(root));
                list = list.child(item);
                count += 1;
            }
        }
        if count == 0 {
            list = list.child(heading("还没有可选的语言模型，请先添加供应商。"));
        }
    }
    if online(root)
        && !app.models.loading
        && !app.panel_read_pending(&PanelRead::Bindings)
        && (!app.models.bindings_ready || app.models.error.is_some())
    {
        list = list.child(entry("重新加载", count, None, |r, _| {
            adapter::dispatch(r, Command::LoadProviders);
            adapter::dispatch(r, Command::LoadBindings);
        }));
        count += 1;
    }
    list.child(widgets::divider())
        .child(entry("管理模型", count, None, |r, tx| {
            shell::go_settings(r, crate::app::state::SettingsTab::Models, tx)
        }))
}

fn bind_model(root: &mut Root, provider: &str, model: &str) {
    if !may_change(root) {
        return;
    }
    let binding = match root.app.models.rebind_chat(provider, model) {
        Ok(binding) => binding,
        Err(issue) => return root.app.toast(ToastKind::Warning, issue),
    };
    adapter::dispatch(
        root,
        Command::PutBindings {
            req: PutModelBindingsRequest {
                bindings: vec![binding],
            },
        },
    );
}
