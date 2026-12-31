use super::{
    Field, Filters, Recipient, Root, SCROLL, Scope, State, current, edit, get, latest, online,
    refilter, supported, wants_history,
};
use crate::ui::{icons, motion, picker, tokens, widgets};
use rune::{Align, El, ScrollSpec, Side, TextEdit, TextStyle, Tx, col, el, row, text, text_input};

pub(super) fn view(root: &Root, width: f32, scope: Scope) -> El {
    let ui = get(root);
    let feed = &ui.feed;
    let t = tokens::tokens();
    let mut search = row()
        .grow(1.0)
        .min_w(0.0)
        .h(32.0)
        .items_center()
        .px(tokens::S2)
        .gap(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.text.alpha(0.05))
        .child(icons::icon("search", 14.0, t.text_secondary))
        .child(
            text_input(&feed.filters.search, TextStyle::new(13.0, 400.0).lh(20.0))
                .single_line()
                .key("swarm-feed-search")
                .label("搜索消息或发送者")
                .placeholder("搜索消息或发送者", t.text_tertiary)
                .color(t.text)
                .min_w(0.0)
                .grow(1.0)
                .on_edit_opt(move |root: &mut Root| {
                    current(root, scope).then(|| &mut edit(root).feed.filters.search)
                })
                .on_input_change(move |root: &mut Root, tx| {
                    if current(root, scope) {
                        refilter(root, tx);
                    }
                }),
        );
    if !feed.filters.search.text.is_empty() {
        search = search.child(
            icons::control("x", "清空搜索", true)
                .key("swarm-feed-clear-search")
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    if current(root, scope) {
                        edit(root).feed.filters.search = TextEdit::default();
                        refilter(root, tx);
                        tx.focus("swarm-feed-search", false);
                    }
                }),
        );
    }
    let mut toggle = icons::control("sliders-horizontal", "筛选消息", true)
        .key("swarm-feed-filters")
        .expanded(feed.show_filters)
        .on_press(move |root: &mut Root| {
            if current(root, scope) {
                let feed = &mut edit(root).feed;
                feed.show_filters = !feed.show_filters;
                feed.menu = None;
            }
        });
    if feed.show_filters {
        toggle = toggle.fill(t.text.alpha(0.06));
    } else if feed.filters.constrained() || feed.paused {
        toggle = toggle.child(
            el().pin(None, Some(2.0), Some(2.0), None)
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(t.accent),
        );
    }
    let mut tools = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S1)
        .child(search)
        .child(toggle);
    if feed.far || feed.end.is_some() || feed.seek.is_some() {
        tools = tools.child(
            icons::control("arrow-down", "回到最新消息", true)
                .key("swarm-latest")
                .fill(t.accent_soft)
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    if current(root, scope) {
                        latest(root, tx);
                    }
                }),
        );
    }
    let mut top = col()
        .key("swarm-feed-toolbar")
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .py(tokens::S2)
        .child(tools);
    if feed.show_filters {
        let max = ((width - 84.0) * 0.5).clamp(70.0, 198.0);
        top = top.child(
            row()
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(tokens::S1)
                .flex_wrap()
                .child(trigger(feed, Field::Sender, max, scope))
                .child(trigger(feed, Field::Recipient, max, scope))
                .child(el().grow(1.0))
                .child(follow(feed, scope)),
        );
        if !feed.index.names.is_empty() {
            top = top.child(chips(feed, width, scope));
        }
    }
    let loading = wants_history(ui);
    if feed.filters.active() || loading {
        let label = if loading && ui.failed {
            "更早消息加载失败，请刷新重试".to_owned()
        } else if loading && (!online(root) || !supported(root)) {
            "仅查找已加载的消息".to_owned()
        } else if loading {
            match feed.seek {
                Some(super::Seek::Reveal(_)) => "正在定位原消息…".into(),
                Some(super::Seek::Earlier(_)) => "正在加载更早消息…".into(),
                None => format!(
                    "正在查找更早的消息 · 已找到 {} 条",
                    feed.index.visible.len()
                ),
            }
        } else {
            format!("匹配 {} 条消息", feed.index.visible.len())
        };
        let mut status = row()
            .w_full()
            .min_w(0.0)
            .items_center()
            .gap(tokens::S2)
            .child(
                widgets::caption(&label)
                    .role("status")
                    .min_w(0.0)
                    .grow(1.0)
                    .wrap_anywhere(),
            );
        if feed.filters.active() {
            status = status.child(
                widgets::button_tx("清除条件", widgets::Tone::Ghost, move |root, tx| {
                    if current(root, scope) {
                        edit(root).feed.filters = Filters::default();
                        refilter(root, tx);
                    }
                })
                .key("swarm-feed-reset"),
            );
        }
        top = top.child(status);
    }
    if let Some(field) = feed.menu {
        top = top.child(menu(feed, field, width, scope));
    }
    top
}

impl Field {
    fn key(self) -> &'static str {
        match self {
            Self::Sender => "swarm-feed-from",
            Self::Recipient => "swarm-feed-to",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Sender => "发送者",
            Self::Recipient => "接收者",
        }
    }

    fn selected(self, filters: &Filters) -> Recipient {
        match self {
            Self::Sender => filters
                .from
                .clone()
                .map_or(Recipient::Any, Recipient::Member),
            Self::Recipient => filters.to.clone(),
        }
    }
}

fn trigger(feed: &State, field: Field, max: f32, scope: Scope) -> El {
    let selected = field.selected(&feed.filters);
    let title = field.title();
    let label = match &selected {
        Recipient::Any => format!("全部{title}"),
        Recipient::Public => "公开留言".into(),
        Recipient::Everyone => "全体成员".into(),
        Recipient::Member(id) => feed
            .index
            .names
            .iter()
            .find(|(name, _)| name == id)
            .map_or_else(|| title.to_owned(), |(_, name)| format!("@{name}")),
    };
    picker::trigger(
        field.key(),
        Some(&label),
        "sliders-horizontal",
        format!("{title} · {label}"),
        max,
        (feed.menu == Some(field)).then_some("swarm-feed-menu"),
        move |root| {
            if current(root, scope) {
                let feed = &mut edit(root).feed;
                feed.menu = (feed.menu != Some(field)).then_some(field);
            }
        },
    )
}

fn menu(feed: &State, field: Field, width: f32, scope: Scope) -> El {
    let t = tokens::tokens();
    let mut options = vec![(Recipient::Any, format!("全部{}", field.title()))];
    if field == Field::Recipient {
        options.push((Recipient::Public, "公开留言".to_owned()));
        options.push((Recipient::Everyone, "全体成员".to_owned()));
    }
    options.extend(
        feed.index
            .names
            .iter()
            .map(|(id, name)| (Recipient::Member(id.clone()), format!("@{name}"))),
    );
    let selected = field.selected(&feed.filters);
    let mut list = col()
        .key("swarm-feed-options")
        .w_full()
        .min_h(0.0)
        .shrink()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .focus_group()
        .no_focus_follows();
    for (i, (value, label)) in options.into_iter().enumerate() {
        list = list.child(picker::entry(
            format!("{}-{i}", field.key()),
            &label,
            i,
            Some(selected == value),
            move |root, tx| {
                if !current(root, scope) {
                    return;
                }
                let filters = &mut edit(root).feed.filters;
                match field {
                    Field::Sender => {
                        filters.from = match &value {
                            Recipient::Member(id) => Some(id.clone()),
                            _ => None,
                        }
                    }
                    Field::Recipient => filters.to = value.clone(),
                }
                refilter(root, tx);
            },
        ));
    }
    let mut popup = col()
        .key("swarm-feed-menu")
        .role("menu")
        .label(field.title())
        .anchored_fit(field.key(), Side::Bottom, Align::Start, tokens::S1)
        .anchored_in("swarm-feed-pane")
        .w(width.min(230.0))
        .max_h(248.0)
        .min_h(0.0)
        .padding(tokens::S1)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .hit()
        .raise()
        .focus_return(field.key())
        .modal(true, move |root: &mut Root| {
            if current(root, scope) {
                edit(root).feed.menu = None;
            }
        });
    if !tokens::display_preferences().reduced_transparency() {
        popup = popup.shadow(4.0, 16.0, t.text.alpha(0.1));
    }
    motion::popover(popup.child(list))
}

fn follow(feed: &State, scope: Scope) -> El {
    let t = tokens::tokens();
    let enabled = !feed.paused;
    row()
        .role("switch")
        .key("swarm-feed-follow")
        .label("跟随最新消息")
        .help("跟随最新消息，上滚阅读时暂停")
        .checked(enabled)
        .focusable(true)
        .h(28.0)
        .gap(tokens::S1)
        .items_center()
        .child(
            el().size(24.0, 14.0)
                .radius(7.0)
                .fill(if enabled { t.accent } else { t.text_tertiary })
                .child(el().size(10.0, 10.0).radius(5.0).fill(t.card).pin(
                    Some(if enabled { 12.0 } else { 2.0 }),
                    Some(2.0),
                    None,
                    None,
                )),
        )
        .child(widgets::caption("跟随"))
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if !current(root, scope) {
                return;
            }
            edit(root).feed.paused = enabled;
            if enabled {
                tx.release_stick_bottom(SCROLL);
            } else {
                latest(root, tx);
            }
        })
}

fn chips(feed: &State, width: f32, scope: Scope) -> El {
    let t = tokens::tokens();
    let mut list = row()
        .key("swarm-feed-people")
        .role("group")
        .label("按发送者显示或隐藏消息")
        .w_full()
        .min_w(0.0)
        .h(32.0)
        .items_center()
        .gap(tokens::S1)
        .scroll_x();
    for (id, name) in &feed.index.names {
        let count = feed.index.counts.get(id).copied().unwrap_or_default();
        let hidden = feed.filters.hidden.contains(id);
        let id = id.clone();
        let help = format!(
            "{} {name} 的消息，已加载 {count} 条",
            if hidden { "显示" } else { "隐藏" }
        );
        let mut chip = row()
            .key(format!("swarm-feed-chip-{id}"))
            .role("checkbox")
            .checked(!hidden)
            .label(format!("{name} 的消息"))
            .help(help)
            .focusable(true)
            .h(26.0)
            .px(tokens::S2)
            .gap(tokens::S1)
            .items_center()
            .radius(tokens::RADIUS_PILL)
            .fill(t.text.alpha(if hidden { 0.02 } else { 0.06 }))
            .hover(t.press_overlay)
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                if !current(root, scope) {
                    return;
                }
                let hidden = &mut edit(root).feed.filters.hidden;
                if !hidden.remove(&id) {
                    hidden.insert(id.clone());
                }
                refilter(root, tx);
            });
        if hidden {
            chip = chip.child(icons::icon("x", 11.0, t.text_tertiary));
        }
        list = list.child(
            chip.child(
                text(name)
                    .font(tokens::caption())
                    .color(if hidden { t.text_tertiary } else { t.text })
                    .max_w((width * 0.35).clamp(60.0, 154.0))
                    .truncate(),
            )
            .child(
                text(count.to_string())
                    .font(tokens::tabular(tokens::caption()))
                    .color(t.text_secondary),
            ),
        );
    }
    list
}
