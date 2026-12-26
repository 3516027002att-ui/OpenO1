//! The preview is an explicit run of one editor snapshot. Switching away drops
//! the whole browser. No listener, file URL, shell command or model call.
#[cfg(windows)]
mod native;

use super::{Buffer, Document, Space, workspace};
use crate::app::{RightTab, ToastKind};
use crate::ui::widgets::Tone;
use crate::ui::{Root, icons, motion, tokens, widgets};
use rune::{El, Tx, col, el, row, text};
use std::sync::Arc;

#[cfg(windows)]
type Lifetime = std::sync::OnceLock<Arc<rune::QuitCleanup>>;

#[derive(Default)]
pub(super) struct Preview {
    #[cfg(windows)]
    session: Option<Run>,
    // Every outstanding browser profile (including the one being retired
    // after a refresh) shares the same lifetime. Idle panels retain no token.
    #[cfg(windows)]
    pending: std::sync::Weak<Lifetime>,
    error: Option<String>,
}

#[cfg(windows)]
struct Run {
    id: u64,
    revision: u64,
    key: u64,
    started: std::time::Instant,
    slot: rune::NativeView,
    prepared: Option<native::Prepared>,
    browser: Option<native::Browser>,
    ready: bool,
}

#[derive(Clone, Copy)]
enum Language {
    Html,
    Script,
    Module,
}

fn language(doc: &Document) -> Option<Language> {
    let ext = doc.path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        Some(Language::Html)
    } else if ext.eq_ignore_ascii_case("js") {
        Some(Language::Script)
    } else if ext.eq_ignore_ascii_case("mjs") {
        Some(Language::Module)
    } else {
        None
    }
}

pub(super) fn supported(doc: &Document) -> bool {
    cfg!(windows) && language(doc).is_some()
}

pub(super) fn stop(root: &mut Root) {
    let preview = &mut root.ui.editor.preview;
    #[cfg(windows)]
    {
        preview.session = None;
    }
    preview.error = None;
}

pub(in crate::ui) fn flush_preview(root: &mut Root, cleanup: &Arc<rune::QuitCleanup>) {
    #[cfg(windows)]
    if let Some(jobs) = root.ui.editor.preview.pending.upgrade() {
        let _ = jobs.set(cleanup.clone());
    }
    #[cfg(not(windows))]
    let _ = cleanup;
    stop(root);
}

pub(super) fn run(root: &mut Root, tx: &mut Tx) {
    let ed = &root.ui.editor;
    let Some((id, doc)) = ed.active.and_then(|id| Some((id, ed.docs.get(&id)?))) else {
        return;
    };
    let Some(lang) = language(doc) else {
        root.app
            .toast(ToastKind::Info, "请选择 HTML 或 JavaScript 文件。");
        return;
    };
    let Buffer::Text { edit, saved, .. } = &doc.buffer else {
        return;
    };
    if edit.is_composing() {
        root.app.toast(ToastKind::Info, "请先确认正在输入的文字。");
        return;
    }
    #[cfg(windows)]
    {
        let Some(handle) = root.ui.handle.clone() else {
            root.app
                .toast(ToastKind::Warning, "请在桌面窗口中运行预览。");
            return;
        };
        // Reuse the immutable snapshot when possible. Only an unsaved buffer
        // needs to be copied on the UI thread before handing it to the worker.
        let source: Arc<str> = if doc.modified || doc.scratch {
            edit.text.as_str().into()
        } else {
            saved.clone()
        };
        let revision = doc.revision;
        let key = root.app.next_operation();
        stop(root);
        root.ui.editor.space = Space::Preview;
        let preview = &mut root.ui.editor.preview;
        let jobs = preview.pending.upgrade().unwrap_or_default();
        preview.pending = Arc::downgrade(&jobs);
        preview.session = Some(Run {
            id,
            revision,
            key,
            started: std::time::Instant::now(),
            slot: rune::NativeView::new(),
            prepared: None,
            browser: None,
            ready: false,
        });
        let result = rune::task::spawn("openo1-preview-page", move || {
            let prepared = native::prepare(lang, source, jobs);
            handle.update_if(move |root, tx| {
                let preview = &mut root.ui.editor.preview;
                let Some(run) = preview.session.as_mut().filter(|p| p.key == key) else {
                    return false;
                };
                match prepared {
                    Ok(page) => run.prepared = Some(page),
                    Err(reason) => {
                        preview.session = None;
                        preview.error = Some(reason);
                    }
                }
                tx.request_poll();
                true
            });
        });
        if result.is_err() {
            preview.session = None;
            preview.error = Some("无法准备预览，请稍后重试。".into());
        }
        tx.request_poll();
    }
    #[cfg(not(windows))]
    {
        let _ = (id, lang, tx, saved);
        root.app
            .toast(ToastKind::Info, "网页预览暂时需要 Windows WebView2。");
    }
}

#[cfg(windows)]
pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let ed = &mut root.ui.editor;
    if ed.space != Space::Preview
        || root.app.nav.right_tab != RightTab::Editor
        || root.app.prefs.right_collapsed
    {
        let was_open = ed.preview.error.is_some() || ed.preview.session.is_some();
        if was_open {
            stop(root);
        }
        return was_open;
    }
    let Some(run) = ed.preview.session.as_mut() else {
        return false;
    };
    if ed.active != Some(run.id)
        || ed
            .docs
            .get(&run.id)
            .is_none_or(|doc| !doc.visible || doc.revision != run.revision)
    {
        stop(root);
        return true;
    }
    match run.advance(root.ui.handle.as_ref(), tx) {
        Ok(changed) => changed,
        Err(reason) => {
            ed.preview.session = None;
            ed.preview.error = Some(reason);
            true
        }
    }
}

#[cfg(not(windows))]
pub(super) fn poll(_: &mut Root, _: &mut Tx) -> bool {
    false
}

#[cfg(windows)]
impl Run {
    fn advance(
        &mut self,
        handle: Option<&rune::AppHandle<Root>>,
        tx: &mut Tx,
    ) -> Result<bool, String> {
        use std::time::Duration;
        if let Some(browser) = &self.browser {
            if browser.ready()? {
                let changed = !self.ready;
                self.ready = true;
                return Ok(changed);
            }
        } else if self.slot.in_window() {
            if let Some(page) = self.prepared.take() {
                let handle = handle.ok_or("预览窗口已关闭。")?;
                self.browser = Some(native::Browser::new(&self.slot, page, handle.clone())?);
            }
        } else {
            // The first layout and platform view attachment follow the click.
            tx.wake_after(Duration::from_millis(32));
        }
        // Do not spin while WebView2 is creating its renderer. Completion
        // callbacks wake the Rune poller directly, including on failures.
        let left = Duration::from_secs(30).saturating_sub(self.started.elapsed());
        if left.is_zero() {
            return Err("加载超时，请检查 WebView2 运行时和页面脚本后重试。".into());
        }
        tx.wake_after(left);
        Ok(false)
    }
}

pub(super) fn view(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let ed = &root.ui.editor;
    let file = ed
        .active
        .and_then(|id| ed.docs.get(&id))
        .filter(|doc| supported(doc) && matches!(doc.buffer, Buffer::Text { .. }));
    let mut pane = col()
        .key("preview-pane")
        .role("region")
        .label("网页预览")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0);
    let Some(doc) = file else {
        let hint = if cfg!(windows) {
            "打开单个 HTML 或 JavaScript 文件，点击运行。"
        } else {
            "网页预览暂时需要 Windows WebView2。"
        };
        let mut empty = col()
            .grow(1.0)
            .w_full()
            .min_h(0.0)
            .items_center()
            .justify_center()
            .gap(10.0)
            .px(20.0)
            .child(icons::icon("browser", 24.0, t.text_secondary))
            .child(text("网页预览").font(tokens::section()).color(t.text))
            .child(widgets::caption(hint).wrap());
        if cfg!(windows) {
            empty = empty.child(
                widgets::button_tx("打开文件", Tone::Secondary, workspace::pick_files)
                    .key("preview-open"),
            );
        }
        return pane.child(empty);
    };
    #[cfg(windows)]
    let running = ed.preview.session.is_some();
    #[cfg(not(windows))]
    let running = false;

    let name = doc.name();
    let mut bar = row()
        .key("preview-actions")
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(5.0)
        .px(8.0)
        .py(5.0)
        .child(
            widgets::caption(&name)
                .help_when_truncated(name.clone())
                .truncate_middle()
                .min_w(0.0)
                .max_w((width - 160.0).max(40.0)),
        )
        .child(el().grow(1.0))
        .child(
            widgets::button("源码", Tone::Ghost, |root| {
                stop(root);
                if let Some(id) = root.ui.editor.active {
                    super::show(root, id);
                }
            })
            .px(6.0)
            .key("preview-source"),
        );
    if running {
        bar = bar
            .child(
                icons::control("refresh-cw", "重新运行当前编辑稿", true)
                    .key("preview-refresh")
                    .on_press(run),
            )
            .child(
                widgets::button("停止", Tone::Secondary, stop)
                    .px(8.0)
                    .key("preview-stop"),
            );
    } else {
        bar = bar.child(
            widgets::button_tx("运行", Tone::Secondary, run)
                .px(10.0)
                .key("preview-run"),
        );
    }
    pane = pane.child(bar).child(widgets::divider());
    #[cfg(windows)]
    if let Some(run) = &ed.preview.session {
        let status = if run.ready {
            "隔离预览 · 仅当前文件"
        } else {
            "正在启动预览…"
        };
        let slot = el()
            .key("preview-surface")
            .label("交互网页")
            .w_full()
            .min_w(0.0)
            .grow(1.0)
            .min_h(0.0)
            .native_view(&run.slot)
            .on_drawn_layout_tx(|root: &mut Root, _, tx| {
                if let Some(run) = &root.ui.editor.preview.session {
                    if let Some(browser) = &run.browser {
                        browser.resize();
                    }
                    tx.request_poll();
                }
                tx.live_only();
            });
        return pane
            .child(slot)
            .child(widgets::divider())
            .child(motion::status_text(
                widgets::caption(status)
                    .role("status")
                    .key(if run.ready {
                        "preview-ready"
                    } else {
                        "preview-starting"
                    })
                    .px(10.0)
                    .py(6.0),
            ));
    }
    let mut body = col()
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .padding(16.0)
        .gap(10.0);
    if let Some(error) = &ed.preview.error {
        body = body.child(widgets::banner(error, Tone::Danger).key("preview-error"));
    }
    pane.child(body.child(widgets::caption("运行当前编辑稿，包含未保存的修改。支持内联样式、脚本和内嵌图片。外部链接与本地文件引用不会加载。").wrap()))
}
