use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ui::{Root, icons, motion, tokens, widgets};
use rune::{
    AppHandle, El, GrowthSpec, ScrollSpec, TextEdit, TextHighlight, Tx, col, el, row, text,
    text_input,
};

use super::open_local;
use super::scan::{Hit, Mode, Options, Scan, Stats};

#[derive(Default)]
pub(super) struct Search {
    input: TextEdit,
    options: Options,
    hits: Vec<Hit>,
    stats: Stats,
    due: Option<Instant>,
    running: bool,
    stopped: bool,
    error: Option<String>,
    more: Option<Box<Scan>>,
    // Workers hold a Weak reference. A new query, project change or shutdown
    // cancels the scan and also invalidates any callbacks already enqueued.
    ticket: Arc<()>,
    revision: u64,
}

impl Search {
    fn reset(&mut self, tx: &mut Tx, delay: Duration) {
        self.ticket = Arc::new(());
        self.revision = self.revision.wrapping_add(1);
        self.hits.clear();
        self.stats = Stats::default();
        self.more = None;
        self.stopped = false;
        self.running = false;
        self.error = None;
        self.due = (!self.input.text.is_empty()).then(|| Instant::now() + delay);
        tx.scroll_to_instant("workspace-results", 0.0, 0.0);
        tx.request_poll();
    }

    pub(super) fn refresh(&mut self, tx: &mut Tx) {
        if !self.input.is_composing() {
            self.reset(tx, Duration::ZERO);
        }
    }

    pub(super) fn poll(&mut self, handle: &AppHandle<Root>, dir: &Path, tx: &mut Tx) -> bool {
        let Some(due) = self.due else { return false };
        let now = Instant::now();
        if due > now {
            tx.wake_after(due - now);
            return false;
        }
        self.due = None;
        self.running = true;
        let ticket = Arc::downgrade(&self.ticket);
        let handle = handle.clone();
        let dir = dir.to_owned();
        let query = self.input.text.clone();
        let opts = self.options;
        let more = self.more.take();
        let job = rune::task::spawn_background("openo1-file-search", move || {
            if ticket.strong_count() == 0 {
                return;
            }
            let result = more
                .map_or_else(|| Scan::new(&dir, &query, opts).map(Box::new), Ok)
                .map(|scan| {
                    scan.page(&ticket, |hits, stats| {
                        let key = ticket.clone();
                        handle.update_if(move |root, _| {
                            let search = &mut root.ui.editor.explorer.search;
                            if key.ptr_eq(&Arc::downgrade(&search.ticket)) {
                                search.hits.extend(hits);
                                search.stats = stats;
                                true
                            } else {
                                false
                            }
                        });
                    })
                });
            handle.update_if(move |root, _| {
                let search = &mut root.ui.editor.explorer.search;
                if !ticket.ptr_eq(&Arc::downgrade(&search.ticket)) {
                    return false;
                }
                search.running = false;
                match result {
                    Ok(more) => search.more = more,
                    Err(error) => search.error = Some(error),
                }
                true
            });
        });
        if job.is_err() {
            self.running = false;
            self.error = Some("无法启动搜索任务。".into());
        }
        true
    }
}

fn input(root: &Root) -> El {
    let t = tokens::tokens();
    let search = &root.ui.editor.explorer.search;
    let mut field = row()
        .w_full()
        .h(34.0)
        .min_w(0.0)
        .items_center()
        .gap(6.0)
        .pl(9.0)
        .pr(3.0)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .border(
            1.0,
            if search.input.focused {
                t.accent.alpha(0.55)
            } else {
                t.separator
            },
        )
        .child(icons::icon("search", 16.0, t.text_tertiary))
        .child(
            text_input(&search.input, tokens::body())
                .single_line()
                .key("workspace-query")
                .label("在目录中搜索")
                .placeholder(
                    match search.options.mode {
                        Mode::Both => "搜索文件名和内容",
                        Mode::Names => "搜索文件名",
                        Mode::Text => "搜索已保存的文本",
                    },
                    t.text_tertiary,
                )
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .h(30.0)
                .on_edit(|root: &mut Root| &mut root.ui.editor.explorer.search.input)
                .on_input_change(|root: &mut Root, tx| {
                    let search = &mut root.ui.editor.explorer.search;
                    if !search.input.is_composing() {
                        search.reset(tx, Duration::from_millis(180));
                    }
                })
                .on_submit(|root: &mut Root, tx| root.ui.editor.explorer.search.refresh(tx)),
        );
    if !search.input.text.is_empty() {
        field = field.child(
            icons::control("x", "清空搜索", true)
                .key("workspace-clear-query")
                .on_press(|root: &mut Root, tx: &mut Tx| {
                    let search = &mut root.ui.editor.explorer.search;
                    search.input = TextEdit::default();
                    search.refresh(tx);
                    tx.focus("workspace-query", false);
                }),
        );
    }
    field
}

fn filter(label: &str, active: bool, change: impl Fn(&mut Options) + 'static) -> El {
    let t = tokens::tokens();
    el().role("button")
        .label(label)
        .checked(active)
        .focusable(true)
        .h(26.0)
        .px(7.0)
        .center()
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .motion(motion::indicator())
        .press_scale(motion::PRESS_SCALE)
        .fill(if active {
            t.accent_soft
        } else {
            rune::Color::TRANSPARENT
        })
        .child(text(label).font(tokens::caption()).color(if active {
            t.accent_text
        } else {
            t.text_secondary
        }))
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            let search = &mut root.ui.editor.explorer.search;
            change(&mut search.options);
            search.refresh(tx);
            tx.focus("workspace-query", false);
        })
}

fn filters(o: Options) -> El {
    let mut bar = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(2.0)
        .flex_wrap();
    for (mode, label, key) in [
        (Mode::Both, "全部", "workspace-find-all"),
        (Mode::Names, "文件名", "workspace-find-name"),
        (Mode::Text, "内容", "workspace-find-text"),
    ] {
        bar = bar.child(filter(label, o.mode == mode, move |o| o.mode = mode).key(key));
    }
    bar.child(el().grow(1.0))
        .child(
            filter("Aa", o.case, |o| o.case = !o.case)
                .key("workspace-case")
                .help("区分大小写")
                .label("区分大小写"),
        )
        .child(
            filter("含忽略项", o.ignored, |o| o.ignored = !o.ignored)
                .key("workspace-ignored")
                .help("包括隐藏项和 .gitignore、.ignore 排除的文件"),
        )
}

fn hit_row(root: &Root, index: usize) -> El {
    let ex = &root.ui.editor.explorer;
    let Some(hit) = ex.search.hits.get(index) else {
        return el();
    };
    let t = tokens::tokens();
    let path = hit.path.clone();
    let rel = ex
        .cwd
        .as_ref()
        .and_then(|dir| path.strip_prefix(dir).ok())
        .unwrap_or(path.as_ref());
    let label = rel.to_string_lossy();
    let position = hit
        .line
        .map_or_else(|| "文件名".to_string(), |n| format!("第 {n} 行"));
    let needle = hit
        .line
        .map(|n| (n, hit.excerpt[hit.mark.clone()].to_owned()));
    let version = (ex.serial, ex.search.revision);
    col()
        .w_full()
        .min_w(0.0)
        .h(56.0)
        .px(8.0)
        .py(5.0)
        .gap(3.0)
        .role("button")
        .label(format!("{label}，{position}，{}", hit.excerpt))
        .focusable(true)
        .radius(8.0)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .motion(motion::indicator())
        .press_scale(motion::PRESS_SCALE)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(5.0)
                .items_center()
                .child(icons::icon("file", 14.0, t.text_tertiary))
                .child(
                    widgets::caption(&label)
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate_middle()
                        .help_when_truncated(label.into_owned()),
                )
                .child(
                    text(position)
                        .font(tokens::tabular(tokens::caption()))
                        .color(t.text_tertiary),
                ),
        )
        .child(
            text(&hit.excerpt)
                .w_full()
                .min_w(0.0)
                .truncate()
                .font(tokens::body())
                .color(t.text)
                .text_highlight(TextHighlight::new(hit.mark.clone(), t.accent_soft)),
        )
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            let ex = &root.ui.editor.explorer;
            if ex.current(&root.app) && version == (ex.serial, ex.search.revision) {
                open_local(root, path.as_ref().to_owned(), needle.clone(), tx);
            }
        })
}

fn results(root: &Root) -> El {
    let ex = &root.ui.editor.explorer;
    let search = &ex.search;
    let display = tokens::display_preferences();
    let version = (ex.serial, search.revision);
    let rows = col()
        .key("workspace-matches")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            search.hits.len(),
            56.0,
            move |_: &Root, i| Cow::Owned(format!("match-{}-{}-{i}", version.0, version.1)),
            move |r: &Root, i| tokens::with_display_preferences(display, || hit_row(r, i)),
        )
        .virtual_rows_version(version)
        .virtual_rows_append_only()
        .virtual_overscan(0.8, 0.25);
    col()
        .key("workspace-results")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(rows)
}

pub(super) fn view(root: &Root) -> El {
    let search = &root.ui.editor.explorer.search;
    let mut pane = col()
        .key("workspace-search-view")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .gap(7.0)
        .child(input(root))
        .child(filters(search.options));
    if let Some(error) = &search.error {
        return pane.child(widgets::banner(error, widgets::Tone::Danger));
    }
    if search.input.text.is_empty() {
        return pane.child(
            widgets::caption("搜索磁盘上的文件，点击匹配行即可定位。")
                .wrap()
                .padding(5.0),
        );
    }
    let active = search.running || search.due.is_some();
    let stats = search.stats;
    let status = if active {
        format!("搜索中 · {} 项 · {} 个文件", search.hits.len(), stats.files)
    } else if search.stopped {
        format!("已停止 · {} 项", search.hits.len())
    } else if search.hits.is_empty() {
        format!("已搜索 {} 个文件，没有匹配项", stats.files)
    } else {
        format!("{} 项 · 已搜索 {} 个文件", search.hits.len(), stats.files)
    };
    let mut summary = row()
        .w_full()
        .h(30.0)
        .min_w(0.0)
        .items_center()
        .gap(4.0)
        .child(
            widgets::caption(&status)
                .font(tokens::tabular(tokens::caption()))
                .min_w(0.0)
                .grow(1.0)
                .truncate(),
        );
    if active {
        summary = summary.child(
            widgets::button("停止", widgets::Tone::Ghost, |root| {
                let search = &mut root.ui.editor.explorer.search;
                search.ticket = Arc::new(());
                search.due = None;
                search.more = None;
                search.running = false;
                search.stopped = true;
            })
            .key("workspace-stop-search"),
        );
    } else if search.more.is_some() {
        summary = summary.child(
            widgets::button_tx("继续搜索", widgets::Tone::Secondary, |root, tx| {
                root.ui.editor.explorer.search.due = Some(Instant::now());
                tx.request_poll();
            })
            .key("workspace-more-results"),
        );
    }
    pane = pane.child(summary).child(results(root));
    if stats.unreadable + stats.skipped > 0 {
        let skipped = format!(
            "{} 项不可读 · {} 个文件跳过内容",
            stats.unreadable, stats.skipped
        );
        pane = pane.child(
            widgets::caption(&skipped)
                .wrap()
                .help("二进制、编码不支持或超过编辑器读取范围的文件只匹配文件名。"),
        );
    }
    pane
}
