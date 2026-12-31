//! Artifact library view: browse, filter, search, reopen, save, pin, verify,
//! relocate, archive, permanently delete, and inspect storage usage / GC.
//! Supports both v2 many-to-one `library_entries` (`managed_blob` vs
//! `external_ref`) and graceful fallback to legacy `/v1/artifacts`.

use rune::{El, SurfaceFit, Tx, col, el, row, text, text_input};

use crate::api::dto::{
    ArtifactCategory, ArtifactMetadata, ExternalRefStatus, LibraryEntry, LibraryStorageMode,
    UpdateArtifactRequest, UpdateLibraryEntryRequest,
};
use crate::app::state::LibraryAction;
use crate::app::{Command, ConnPhase, Screen, ToastKind};
use crate::features::artifacts;
use crate::ui::{Root, adapter, editor, icons, motion, tokens, widgets};

fn ready(root: &Root) -> bool {
    root.app.conn.phase == ConnPhase::Ready
        && root.app.conn.resync_pending.is_none()
        && root.app.client().is_some()
        && !root.app.is_preview()
}

fn supported(root: &Root) -> bool {
    root.app.health.as_ref().is_none_or(|h| h.artifact_library)
}

fn use_v2(root: &Root) -> bool {
    root.app.health.as_ref().is_some_and(|h| h.library_v2)
}

fn reload(root: &mut Root) {
    if !ready(root) || !supported(root) {
        return;
    }
    root.app.library.action = None;
    root.app.library.query = root.ui.library_query.text.trim().to_owned();
    adapter::dispatch(root, Command::LoadLibrary { reset: true });
}

fn set_filter(root: &mut Root, category: ArtifactCategory, only_archived: bool) {
    let lib = &mut root.app.library;
    if lib.category == category && lib.only_archived == only_archived {
        return;
    }
    lib.category = category;
    lib.only_archived = only_archived;
    reload(root);
}

fn active(root: &Root, id: &str) -> Option<LibraryAction> {
    let (target, action) = root.app.library.action.as_ref()?;
    (target == id).then_some(*action)
}

pub(super) fn dismiss(root: &mut Root, tx: &mut Tx) -> bool {
    let Some((id, _)) = root.app.library.action.take() else {
        return false;
    };
    tx.focus(format!("library-more-{id}"), true);
    true
}

fn show_action(root: &mut Root, tx: &mut Tx, id: &str, action: LibraryAction) {
    if !ready(root)
        || root.app.nav.screen != Screen::Library
        || root.app.library.updating.contains(id)
        || !root.app.library.entries.iter().any(|entry| entry.id == id)
    {
        return;
    }
    root.app.library.action = Some((id.to_owned(), action));
    match action {
        LibraryAction::More => tx.focus(format!("library-more-{id}"), true),
        LibraryAction::Rename => tx.focus(format!("library-rename-input-{id}"), true),
        LibraryAction::ConfirmDelete => tx.focus(format!("library-cancel-{id}"), true),
    }
    tx.scroll_into_view_in("library", format!("library-entry-{id}"));
}

fn run_library_action(
    root: &mut Root,
    target: Option<&str>,
    label: &'static str,
    work: impl FnOnce(&crate::api::Client) -> Result<String, crate::api::ApiError> + Send + 'static,
) {
    if !ready(root) || !use_v2(root) || root.app.nav.screen != Screen::Library {
        return;
    }
    let (Some(client), Some(handle)) = (root.app.client.clone(), root.ui.handle.clone()) else {
        return;
    };
    if let Some(id) = target {
        if active(root, id).is_none() || !root.app.library.updating.insert(id.to_owned()) {
            return;
        }
        root.app.library.action = None;
    } else if std::mem::replace(&mut root.app.library.gc_running, true) {
        return;
    }
    let daemon = root.app.conn.daemon_generation;
    let id = target.map(str::to_owned);
    if rune::task::spawn(label, move || {
        let res = work(&client);
        handle.update(move |root, tx| {
            if root.app.conn.daemon_generation != daemon {
                return;
            }
            finish_action(root, id.as_deref());
            match res {
                Ok(message) => {
                    root.app.toast(ToastKind::Info, message);
                    if root.app.nav.screen == Screen::Library && ready(root) {
                        adapter::dispatch(root, Command::LoadLibrary { reset: true });
                    }
                }
                Err(err) => root.app.toast(ToastKind::Warning, err.user_message()),
            }
            tx.request_poll();
        });
    })
    .is_err()
    {
        finish_action(root, target);
        root.app
            .toast(ToastKind::Warning, "无法启动资料库操作，请重试");
    }
}

fn finish_action(root: &mut Root, target: Option<&str>) {
    if let Some(id) = target {
        root.app.library.updating.remove(id);
    } else {
        root.app.library.gc_running = false;
    }
}

fn run_gc(root: &mut Root) {
    run_library_action(root, None, "openo1-library-gc", |client| {
        let report = artifacts::run_gc(client)?;
        Ok(format!(
            "已清理 {} 个未引用缓存，释放 {}",
            report.deleted_blob_files,
            tokens::human_bytes(report.reclaimed_bytes)
        ))
    });
}

pub fn view(root: &Root, width: f32) -> El {
    let compact = width - 2.0 * tokens::S6 < 650.0;
    let t = tokens::tokens();
    let lib = &root.app.library;
    let online = ready(root);
    let v2 = use_v2(root);

    let header = row()
        .w_full()
        .items_center()
        .gap(tokens::S2)
        .flex_wrap()
        .child(text("资料库").font(tokens::title()).color(t.text).grow(1.0))
        .child(
            widgets::button(
                if lib.loading {
                    "正在刷新…"
                } else {
                    "刷新"
                },
                widgets::Tone::Secondary,
                reload,
            )
            .key("library-refresh")
            .press_on_return()
            .disabled(!online || !supported(root) || lib.loading),
        );

    let mut body = col()
        .w_full()
        .max_w(820.0)
        .min_w(0.0)
        .gap(tokens::S4)
        .child(header)
        .child(widgets::divider());

    if !online {
        body = body.child(
            widgets::caption("未连接到本机服务，连接恢复后可浏览资料库。")
                .role("status")
                .wrap(),
        );
    } else if !supported(root) {
        body = body.child(widgets::banner(
            "请更新并重启本机服务以使用资料库。",
            widgets::Tone::Secondary,
        ));
    } else {
        body = body.child(controls(root));
        if let Some(err) = &lib.error {
            body = body.child(motion::failure_feedback(
                row()
                    .w_full()
                    .items_center()
                    .gap(tokens::S3)
                    .child(
                        widgets::caption(&format!("加载资料库失败：{err}"))
                            .color(t.warn)
                            .role("alert")
                            .grow(1.0)
                            .wrap(),
                    )
                    .child(
                        widgets::button("重试", widgets::Tone::Secondary, reload).press_on_return(),
                    ),
            ));
        }
        let is_empty = if v2 {
            lib.entries.is_empty()
        } else {
            lib.items.is_empty()
        };
        let usage = lib
            .usage
            .as_ref()
            .filter(|_| v2)
            .map(|u| usage_bar(root, u));
        if lib.loading && is_empty {
            body = body.child(widgets::caption("正在加载资料库…").role("status"));
        } else if is_empty && lib.error.is_none() {
            let filtered = !lib.query.is_empty() || lib.category != ArtifactCategory::All;
            let title = if filtered {
                "没有找到匹配的文件"
            } else if lib.only_archived {
                "没有已归档的文件"
            } else {
                "资料库还是空的"
            };
            let detail = if filtered {
                "试试更换关键词或筛选条件。"
            } else if lib.only_archived {
                "归档的文件会收纳在这里，随时可以恢复。"
            } else {
                "普通对话和任务中的附件会保存在这里。"
            };
            body = body
                .child(widgets::empty_state(title, detail))
                .children(usage);
        } else {
            body = body.children(usage);
            let mut list = col().key("library-list").w_full().min_w(0.0).pb(tokens::S4);
            if v2 {
                if !compact {
                    list = list.child(column_labels());
                }
                for entry in &lib.entries {
                    list = list.child(entry_row(root, entry, compact));
                }
            } else {
                for item in &lib.items {
                    list = list.child(artifact_row(root, item, compact));
                }
            }
            body = body.child(list);
            if lib.next_before_ts_ms.is_some() && lib.next_before_id.is_some() {
                body = body.child(
                    row().w_full().justify_center().pt(tokens::S2).child(
                        widgets::button(
                            if lib.loading_more {
                                "正在加载…"
                            } else {
                                "加载更多"
                            },
                            widgets::Tone::Secondary,
                            |root| {
                                adapter::dispatch(root, Command::LoadLibrary { reset: false });
                            },
                        )
                        .key("library-load-more")
                        .press_on_return()
                        .disabled(lib.loading_more),
                    ),
                );
            }
        }
    }

    col()
        .key("library")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .items_center()
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .padding(tokens::S6)
        .fill(t.bg)
        .child(body)
}

fn usage_bar(root: &Root, usage: &crate::api::dto::LibraryStorageUsage) -> El {
    let t = tokens::tokens();
    let open = root.app.library.usage_open;
    let cleaning = root.app.library.gc_running;
    let mut line = row()
        .w_full()
        .items_center()
        .flex_wrap()
        .gap(tokens::S2)
        .child(
            row()
                .key("library-usage-toggle")
                .press_on_return()
                .role("button")
                .focusable(true)
                .label("存储详情")
                .expanded(open)
                .h(28.0)
                .px(tokens::S2)
                .items_center()
                .gap(tokens::S1)
                .radius(tokens::RADIUS_SM)
                .hover(t.sidebar_bg)
                .press(t.press_overlay)
                .child(widgets::caption("存储详情"))
                .child(icons::icon(
                    if open { "chevron-up" } else { "chevron-down" },
                    14.0,
                    t.text_secondary,
                ))
                .on_press(|root: &mut Root| {
                    root.app.library.usage_open = !root.app.library.usage_open;
                }),
        );
    if cleaning || usage.unreferenced_blob_count > 0 {
        line = line
            .child(widgets::caption(&format!(
                "可清理 {}",
                tokens::human_bytes(usage.unreferenced_blob_bytes)
            )))
            .child(
                widgets::button(
                    if cleaning {
                        "正在清理…"
                    } else {
                        "清理未引用缓存"
                    },
                    widgets::Tone::Ghost,
                    run_gc,
                )
                .key("library-gc-btn")
                .press_on_return()
                .h(28.0)
                .disabled(cleaning),
            );
    }
    let mut bar = col()
        .key("library-usage-bar")
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .child(line);
    if open {
        let mut details = row()
            .w_full()
            .items_center()
            .gap(tokens::S3)
            .flex_wrap()
            .px(tokens::S2);
        for (name, count, size) in [
            (
                "资料库托管",
                usage.managed_entry_count,
                usage.managed_entry_bytes,
            ),
            (
                "本地引用",
                usage.external_ref_count,
                usage.external_ref_bytes,
            ),
            (
                "固定副本",
                usage.pinned_fallback_count,
                usage.pinned_fallback_bytes,
            ),
            (
                "内部/历史缓存",
                usage.internal_blob_count,
                usage.internal_blob_bytes,
            ),
        ] {
            if count > 0 {
                details = details.child(
                    widgets::caption(&format!("{name} {count}（{}）", tokens::human_bytes(size)))
                        .font(tokens::tabular(tokens::caption())),
                );
            }
        }
        if usage.unreferenced_blob_count == 0 {
            details = details.child(widgets::caption("暂无可清理的缓存"));
        }
        bar = bar.child(details);
    }
    bar
}

fn controls(root: &Root) -> El {
    let t = tokens::tokens();
    let lib = &root.app.library;
    let search_bar = row()
        .w_full()
        .items_center()
        .gap(tokens::S2)
        .flex_wrap()
        .child(
            row()
                .grow(1.0)
                .min_w(180.0)
                .h(34.0)
                .px(tokens::S3)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .border(1.0, t.separator)
                .child(icons::icon("search", 15.0, t.text_tertiary))
                .child(
                    text_input(&root.ui.library_query, tokens::body())
                        .single_line()
                        .key("library-search-input")
                        .label("搜索资料库")
                        .placeholder("搜索文件名、类型或路径…", t.text_tertiary)
                        .color(t.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .no_focus_ring()
                        .on_edit(|root: &mut Root| &mut root.ui.library_query)
                        .on_submit(|root: &mut Root, _| reload(root)),
                ),
        )
        .child(
            widgets::button("搜索", widgets::Tone::Secondary, reload)
                .key("library-search-submit")
                .press_on_return()
                .disabled(lib.loading),
        );

    let filters = row()
        .w_full()
        .items_center()
        .gap(tokens::S2)
        .flex_wrap()
        .role("tablist")
        .label("资料库筛选")
        .child(
            widgets::chip(
                "全部",
                !lib.only_archived && lib.category == ArtifactCategory::All,
                |root| set_filter(root, ArtifactCategory::All, false),
            )
            .key("library-filter-all")
            .press_on_return(),
        )
        .child(
            widgets::chip(
                "文档与代码",
                !lib.only_archived && lib.category == ArtifactCategory::Document,
                |root| set_filter(root, ArtifactCategory::Document, false),
            )
            .key("library-filter-document")
            .press_on_return(),
        )
        .child(
            widgets::chip(
                "图片",
                !lib.only_archived && lib.category == ArtifactCategory::Image,
                |root| set_filter(root, ArtifactCategory::Image, false),
            )
            .key("library-filter-image")
            .press_on_return(),
        )
        .child(
            widgets::chip("已归档", lib.only_archived, |root| {
                set_filter(root, ArtifactCategory::All, true)
            })
            .key("library-filter-archived")
            .press_on_return(),
        );

    col()
        .w_full()
        .gap(tokens::S3)
        .child(search_bar)
        .child(filters)
}

fn badge(label: &str, warn: bool) -> El {
    let t = tokens::tokens();
    let fg = if warn { t.warn } else { t.text_secondary };
    row()
        .px(6.0)
        .py(2.0)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .border(1.0, if warn { t.warn } else { t.separator })
        .child(text(label).font(tokens::caption()).color(fg))
}

fn submit_entry_rename(root: &mut Root, entry_id: &str) {
    if active(root, entry_id) != Some(LibraryAction::Rename)
        || root.ui.library_rename.is_composing()
    {
        return;
    }
    let cleaned: String = root
        .ui
        .library_rename
        .text
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim().to_owned();
    if trimmed.is_empty() {
        root.app.toast(ToastKind::Warning, "文件名不能为空");
        return;
    }
    let eid = entry_id.to_owned();
    let req = UpdateLibraryEntryRequest {
        display_name: Some(trimmed),
        archived: None,
    };
    run_library_action(root, Some(entry_id), "openo1-library-rename", move |c| {
        artifacts::update_entry(c, &eid, &req)?;
        Ok("已重命名".into())
    });
}

const KIND_W: f32 = 48.0;
const SOURCE_W: f32 = 104.0;
const SIZE_W: f32 = 68.0;
const DATE_W: f32 = 124.0;

fn column_labels() -> El {
    row().w_full().items_center().gap(tokens::S2).pl(40.0).pb(tokens::S2)
        .child(widgets::caption("文件名").min_w(0.0).grow(1.0))
        .child(row().w(KIND_W).child(widgets::caption("类型")))
        .child(row().w(SOURCE_W).child(widgets::caption("来源")))
        .child(row().w(SIZE_W).justify_end().child(widgets::caption("大小")))
        .child(row().w(DATE_W).justify_end().child(widgets::caption("更新时间")))
        .child(el().w(28.0))
}

fn file_kind(name: &str, mime: &str) -> String {
    if let Some(ext) = std::path::Path::new(name).extension().and_then(|s| s.to_str())
        && !ext.is_empty() && ext.len() <= 6 && ext.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return ext.to_ascii_uppercase();
    }
    match mime.split('/').next() {
        Some("image") => "图片",
        Some("text") => "文本",
        Some("audio") => "音频",
        Some("video") => "视频",
        _ if mime == "application/pdf" => "PDF",
        _ => "文件",
    }.to_owned()
}

struct FileRow<'a> {
    id: &'a str,
    name: &'a str,
    mime: &'a str,
    artifact_id: Option<&'a str>,
    source: &'static str,
    location: Option<&'a str>,
    bytes: u64,
    updated: u64,
}

fn save_as(id: &str, artifact_id: &str, name: &str) -> El {
    let save_id = artifact_id.to_owned();
    let save_name = crate::ui::message::sanitize_save_name(name, "artifact");
    widgets::button_tx("另存为", widgets::Tone::Ghost, move |root, tx| {
        let art_id = save_id.clone();
        let daemon = root.app.conn.daemon_generation;
        let options = rune::FileDialogOptions {
            title: "另存为".into(),
            file_name: Some(save_name.clone()),
            ..Default::default()
        };
        tx.save_file(options, move |root: &mut Root, result, _| {
            if daemon != root.app.conn.daemon_generation {
                return;
            }
            match result {
                Ok(Some(dest)) => adapter::download_artifact(root, art_id, dest),
                Ok(None) => {}
                Err(err) => root
                    .app
                    .toast(ToastKind::Warning, format!("无法打开保存对话框：{err}")),
            }
        });
    })
    .key(format!("library-save-{id}"))
    .press_on_return()
    .label(format!("另存为 {name}"))
    .px(tokens::S2)
    .h(28.0)
}

fn file_line(
    root: &Root,
    file: FileRow<'_>,
    compact: bool,
    open: impl Fn(&mut Root) + 'static,
    trailing: El,
) -> El {
    let t = tokens::tokens();
    let is_image = file.mime.starts_with("image/");
    let icon = el()
        .size(32.0, 32.0)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg);
    let icon =
        if is_image && let Some(img) = file.artifact_id.and_then(|id| root.ui.previews.get(id)) {
            icon.pixels_fit(img.pixels(), SurfaceFit::Fit)
        } else {
            icon.center().child(icons::icon(
                if is_image { "capture" } else { "file" },
                16.0,
                t.text_secondary,
            ))
        };
    let id = file.id;
    let name = file.name;
    let kind = file_kind(name, file.mime);
    let help = match file.location {
        Some(path) => format!("{name} · {}\n{path}", file.mime),
        None => format!("{name} · {}", file.mime),
    };
    let source = widgets::caption(file.source).color(t.text_secondary);
    let kind = widgets::caption(&kind).color(t.text_secondary).truncate().help(file.mime.to_owned());
    let meta = |label: String| {
        text(label)
            .font(tokens::tabular(tokens::caption()))
            .color(t.text_secondary)
    };
    let size = tokens::human_bytes(file.bytes);
    let date = crate::platform::time::format_local(file.updated);
    let length = meta(size.clone()).help(format!("{} 字节", file.bytes));
    let time = meta(date.clone());
    let mut main = row()
        .key(format!("library-open-{id}"))
        .press_on_return()
        .role("button")
        .label(format!("打开 {name}，{}，{size}，{date}", file.source))
        .help(help)
        .focusable(true)
        .grow(1.0)
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .hover(t.sidebar_bg)
        .press(t.press_overlay)
        .child(icon.key("file-icon"))
        .child(
            text(name)
                .key("file-title")
                .min_w(0.0)
                .grow(1.0)
                .font(tokens::body())
                .color(t.text)
                .truncate_middle(),
        )
        .on_press(open);
    let mut rest = None;
    if compact {
        rest = Some(
            row()
                .key("file-meta")
                .w_full()
                .min_w(0.0)
                .pl(40.0)
                .gap(tokens::S2)
                .items_center()
                .flex_wrap()
                .child(row().w(KIND_W).child(kind))
                .child(row().w(SOURCE_W).child(source))
                .child(row().w(SIZE_W).justify_end().child(length))
                .child(row().w(DATE_W).justify_end().child(time)),
        );
    } else {
        main = main
            .child(row().key("kind").w(KIND_W).child(kind))
            .child(row().key("source").w(SOURCE_W).child(source))
            .child(row().key("length").w(SIZE_W).justify_end().child(length))
            .child(row().key("updated").w(DATE_W).justify_end().child(time));
    }
    let mut actions = row().gap(tokens::S1).items_center().justify_end();
    if !use_v2(root) && let Some(aid) = file.artifact_id {
        if !compact {
            actions = actions.w(108.0);
        }
        actions = actions.child(save_as(id, aid, name));
    }
    col()
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(tokens::S2)
                .items_center()
                .child(main)
                .child(actions.child(trailing)),
        )
        .children(rest)
}

fn entry_row(root: &Root, entry: &LibraryEntry, compact: bool) -> El {
    let t = tokens::tokens();
    let id = &entry.id;
    let open_artifact_id = entry
        .artifact_id
        .as_deref()
        .or(entry.fallback_artifact_id.as_deref());
    let xref = entry.external_ref.as_ref();
    let open_id_opt = open_artifact_id.map(str::to_owned);
    let open_name = entry.display_name.clone();
    let open_mime = entry.mime_type.clone();
    let open_len = entry.byte_len;
    let open_local_path = xref.map(|x| std::path::PathBuf::from(&x.canonical_path));
    let open_status = xref.map(|x| x.status);
    let open_fn = move |root: &mut Root| {
        if let Some(ref aid) = open_id_opt {
            editor::open_artifact(
                root,
                editor::ArtifactOpenRequest {
                    artifact_id: aid.clone(),
                    name: open_name.clone(),
                    mime_type: open_mime.clone(),
                    byte_len: open_len,
                },
            );
        } else if let Some(ref path) = open_local_path {
            match open_status {
                Some(ExternalRefStatus::CloudPlaceholder) => {
                    root.app.toast(
                        ToastKind::Warning,
                        "文件当前为云端占位符，请先在云盘下载到本地后再打开（避免自动回水）。",
                    );
                }
                Some(
                    ExternalRefStatus::Missing
                    | ExternalRefStatus::InRecycleBin
                    | ExternalRefStatus::OfflineVolume,
                ) => {
                    root.app.toast(
                        ToastKind::Warning,
                        "本地文件当前不可用，可在「更多操作」中检查或重新定位。",
                    );
                }
                _ => {
                    let op = root.app.next_operation();
                    editor::register(root, op, path.clone(), false, false);
                }
            }
        }
    };
    let action = active(root, id);
    let busy = root.app.library.updating.contains(id);
    let more_id = id.clone();
    let more = icons::control("more", &format!("更多操作 · {}", entry.display_name), !busy)
        .key(format!("library-more-{id}"))
        .press_on_return()
        .expanded(action.is_some())
        .on_press(move |root: &mut Root, tx: &mut Tx| {
            if active(root, &more_id).is_some() {
                dismiss(root, tx);
            } else {
                show_action(root, tx, &more_id, LibraryAction::More);
            }
        });
    let file = FileRow {
        id,
        name: &entry.display_name,
        mime: &entry.mime_type,
        artifact_id: open_artifact_id,
        location: xref.map(|x| x.canonical_path.as_str()),
        source: if entry.storage_mode == LibraryStorageMode::ExternalRef {
            if entry.fallback_artifact_id.is_some() {
                "本地引用 · 已固定"
            } else {
                "本地引用（仅本机）"
            }
        } else {
            "托管副本"
        },
        bytes: entry.byte_len,
        updated: entry.updated_at_ms,
    };
    let mut body = col()
        .key(format!("library-entry-{id}"))
        .w_full()
        .min_w(0.0)
        .gap(tokens::S2)
        .pb(tokens::S2)
        .child(widgets::divider())
        .child(file_line(root, file, compact, open_fn, more));
    if let Some(x) = xref
        && let Some(label) = x.status.badge()
    {
        let warn = !matches!(
            x.status,
            ExternalRefStatus::Relocated | ExternalRefStatus::ModifiedByAgent
        );
        body = body.child(row().pl(40.0).child(badge(label, warn)));
    }
    if let Some(action) = action {
        let details = match action {
            LibraryAction::More => entry_actions(entry).key("file-options"),
            LibraryAction::Rename => rename_input(root, entry).key("file-rename"),
            LibraryAction::ConfirmDelete => confirm_delete(entry).key("file-delete"),
        };
        body = body.child(
            col()
                .key(format!("library-actions-{id}"))
                .role("group")
                .label(format!("文件操作 · {}", entry.display_name))
                .min_w(0.0)
                .w_full()
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .child(details),
        );
    }
    body
}

fn entry_actions(entry: &LibraryEntry) -> El {
    let id = &entry.id;
    let rename_id = id.clone();
    let initial = entry.display_name.clone();
    let mut actions = row()
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .items_center()
        .flex_wrap()
        .child(
            widgets::button_tx("重命名", widgets::Tone::Ghost, move |root, tx| {
                root.ui.library_rename = rune::TextEdit::new(&initial);
                show_action(root, tx, &rename_id, LibraryAction::Rename);
            })
            .key(format!("library-rename-{id}"))
            .press_on_return()
            .h(28.0),
        );

    if let Some(aid) = entry.artifact_id.as_deref().or(entry.fallback_artifact_id.as_deref()) {
        actions = actions.child(save_as(id, aid, &entry.display_name));
    }
    if entry.storage_mode == LibraryStorageMode::ExternalRef && entry.fallback_artifact_id.is_none()
    {
        let pin_id = id.clone();
        actions = actions.child(
            widgets::button("固定为独立副本", widgets::Tone::Ghost, move |root| {
                let eid = pin_id.clone();
                run_library_action(root, Some(&pin_id), "openo1-library-pin", move |c| {
                    artifacts::pin_entry(c, &eid)?;
                    Ok("已固定为独立副本".into())
                });
            })
            .key(format!("library-pin-{id}"))
            .press_on_return()
            .h(28.0),
        );
    }
    if let Some(x) = &entry.external_ref {
        let verify_id = id.clone();
        let verify_ref = x.id.clone();
        actions = actions.child(
            widgets::button("检查", widgets::Tone::Ghost, move |root| {
                let xid = verify_ref.clone();
                run_library_action(root, Some(&verify_id), "openo1-xref-verify", move |c| {
                    let result = artifacts::verify_external_ref(c, &xid, None)?;
                    Ok(result
                        .external_ref
                        .status
                        .badge()
                        .unwrap_or("本地文件可用")
                        .to_owned())
                });
            })
            .key(format!("library-verify-{id}"))
            .press_on_return()
            .h(28.0),
        );
        let relocate_id = id.clone();
        let relocate_ref = x.id.clone();
        actions = actions.child(
            widgets::button_tx("重新定位", widgets::Tone::Ghost, move |root, tx| {
                let eid = relocate_id.clone();
                let xid = relocate_ref.clone();
                let daemon = root.app.conn.daemon_generation;
                tx.open_file(
                    rune::FileDialogOptions {
                        title: "重新定位本地文件".into(),
                        ..Default::default()
                    },
                    move |root: &mut Root, result, _| {
                        if daemon != root.app.conn.daemon_generation
                            || active(root, &eid) != Some(LibraryAction::More)
                        {
                            return;
                        }
                        match result {
                            Ok(Some(paths)) => {
                                if let Some(first) = paths.into_iter().next() {
                                    let path = first.to_string_lossy().into_owned();
                                    run_library_action(
                                        root,
                                        Some(&eid),
                                        "openo1-xref-relocate",
                                        move |c| {
                                            artifacts::relocate_external_ref(c, &xid, &path)?;
                                            Ok("已更新本地引用路径".into())
                                        },
                                    );
                                }
                            }
                            Ok(None) => {}
                            Err(err) => root
                                .app
                                .toast(ToastKind::Warning, format!("无法打开文件对话框：{err}")),
                        }
                    },
                );
            })
            .key(format!("library-relocate-{id}"))
            .press_on_return()
            .h(28.0),
        );
    }
    let archive_id = id.clone();
    let archive = !entry.archived;
    actions = actions.child(
        widgets::button(
            if archive { "归档" } else { "恢复" },
            widgets::Tone::Ghost,
            move |root| {
                let eid = archive_id.clone();
                let req = UpdateLibraryEntryRequest {
                    display_name: None,
                    archived: Some(archive),
                };
                run_library_action(
                    root,
                    Some(&archive_id),
                    "openo1-library-archive",
                    move |c| {
                        artifacts::update_entry(c, &eid, &req)?;
                        Ok(if archive { "已归档" } else { "已恢复" }.into())
                    },
                );
            },
        )
        .key(format!("library-archive-{id}"))
        .press_on_return()
        .h(28.0),
    );
    let delete_id = id.clone();
    let detail = match &entry.external_ref {
        Some(x) => format!("{}  ·  {}", entry.mime_type, x.canonical_path),
        None => entry.mime_type.clone(),
    };
    col()
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .child(
            widgets::caption(&detail)
                .w_full()
                .wrap_anywhere()
                .px(tokens::S2),
        )
        .child(actions)
        .child(widgets::divider())
        .child(
            row().child(
                widgets::button_tx("删除", widgets::Tone::Ghost, move |root, tx| {
                    show_action(root, tx, &delete_id, LibraryAction::ConfirmDelete);
                })
                .key(format!("library-delete-{id}"))
                .press_on_return()
                .h(28.0),
            ),
        )
}

fn cancel(id: &str) -> El {
    widgets::button_tx("取消", widgets::Tone::Ghost, |root, tx| {
        dismiss(root, tx);
    })
    .key(format!("library-cancel-{id}"))
    .press_on_return()
    .h(28.0)
}

fn confirm_delete(entry: &LibraryEntry) -> El {
    let id = &entry.id;
    let eid = id.clone();
    let pure_external = entry.storage_mode == LibraryStorageMode::ExternalRef
        && entry.fallback_artifact_id.is_none()
        && entry.artifact_id.is_none();
    let consequence = if pure_external {
        "只移除本机引用，原文件会保留。"
    } else {
        "此操作无法撤销。仍被引用或在保护期内的副本会保留。"
    };
    let label = format!("从资料库永久删除「{}」？{consequence}", entry.display_name);
    col()
        .w_full()
        .min_w(0.0)
        .gap(tokens::S2)
        .child(
            text(label)
                .w_full()
                .wrap_anywhere()
                .font(tokens::body())
                .color(tokens::tokens().text),
        )
        .child(
            row()
                .gap(tokens::S2)
                .items_center()
                .child(cancel(id))
                .child(
                    widgets::button("确认删除", widgets::Tone::Danger, move |root| {
                        if active(root, &eid) != Some(LibraryAction::ConfirmDelete) {
                            return;
                        }
                        let target = eid.clone();
                        run_library_action(root, Some(&eid), "openo1-library-delete", move |c| {
                            let response = artifacts::delete_entry(c, &target)?;
                            Ok(if !response.deleted {
                                "此条目已不在资料库中".to_owned()
                            } else if pure_external {
                                "已从资料库移除本地引用，本机原文件未受影响".to_owned()
                            } else if response.gc.deleted_blob_files > 0 {
                                format!(
                                    "已从资料库移除，并释放 {}",
                                    tokens::human_bytes(response.gc.reclaimed_bytes)
                                )
                            } else {
                                "已从资料库移除，未释放磁盘空间".to_owned()
                            })
                        });
                    })
                    .key(format!("library-delete-confirm-{id}"))
                    .press_on_return()
                    .h(28.0),
                ),
        )
}

fn rename_input(root: &Root, entry: &LibraryEntry) -> El {
    let id = &entry.id;
    let t = tokens::tokens();
    let submit_id = id.clone();
    let save_id = id.clone();
    row()
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .items_center()
        .child(
            text_input(&root.ui.library_rename, tokens::body())
                .single_line()
                .key(format!("library-rename-input-{id}"))
                .label("重命名资料库条目")
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .h(30.0)
                .px(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.bg)
                .border(1.0, t.separator)
                .on_edit(|root: &mut Root| &mut root.ui.library_rename)
                .on_submit(move |root: &mut Root, _| submit_entry_rename(root, &submit_id)),
        )
        .child(
            widgets::button("保存", widgets::Tone::Primary, move |root| {
                submit_entry_rename(root, &save_id);
            })
            .key(format!("library-rename-save-{id}"))
            .press_on_return()
            .h(28.0),
        )
        .child(cancel(id))
}

fn display_name(item: &ArtifactMetadata) -> String {
    item.original_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let short: String = item.artifact_id.chars().take(16).collect();
            if item.mime_type.starts_with("image/") {
                format!("{short}.{}", crate::ui::message::image_ext(&item.mime_type))
            } else {
                short
            }
        })
}

fn added_at_ms(item: &ArtifactMetadata) -> u64 {
    item.metadata
        .get("library_added_at_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(item.created_at_ms)
}

fn artifact_row(root: &Root, item: &ArtifactMetadata, compact: bool) -> El {
    let name = display_name(item);
    let id = &item.artifact_id;
    let open_req = editor::ArtifactOpenRequest {
        artifact_id: id.clone(),
        name: name.clone(),
        mime_type: item.mime_type.clone(),
        byte_len: item.byte_len,
    };
    let archive_id = id.clone();
    let next_archived = !item.archived;
    let archive = widgets::button(
        if item.archived { "恢复" } else { "归档" },
        widgets::Tone::Ghost,
        move |root| {
            adapter::dispatch(
                root,
                Command::UpdateArtifact {
                    artifact_id: archive_id.clone(),
                    req: UpdateArtifactRequest {
                        original_name: None,
                        archived: Some(next_archived),
                    },
                },
            );
        },
    )
    .key(format!("library-archive-{id}"))
    .press_on_return()
    .px(tokens::S1)
    .h(28.0)
    .disabled(root.app.library.updating.contains(id));
    let file = FileRow {
        id,
        name: &name,
        mime: &item.mime_type,
        artifact_id: Some(id),
        source: "托管副本",
        location: None,
        bytes: item.byte_len,
        updated: added_at_ms(item),
    };
    col()
        .key(format!("library-item-{id}"))
        .w_full()
        .min_w(0.0)
        .gap(tokens::S2)
        .pb(tokens::S2)
        .child(widgets::divider())
        .child(file_line(
            root,
            file,
            compact,
            move |root| {
                editor::open_artifact(root, open_req.clone());
            },
            archive,
        ))
}
