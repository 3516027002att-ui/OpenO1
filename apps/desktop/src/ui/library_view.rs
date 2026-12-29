//! Artifact library view: browse, filter, search, reopen, save, pin, verify,
//! relocate, archive, permanently delete, and inspect storage usage / GC.
//! Supports both v2 many-to-one `library_entries` (`managed_blob` vs
//! `external_ref`) and graceful fallback to legacy `/v1/artifacts`.

use rune::{El, SurfaceFit, Tx, col, el, row, text, text_input};

use crate::api::dto::{
    ArtifactCategory, ArtifactMetadata, ExternalRefStatus, LibraryEntry, LibraryStorageMode,
    UpdateArtifactRequest, UpdateLibraryEntryRequest,
};
use crate::app::{Command, ConnPhase, ToastKind};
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

fn run_library_action<T, F>(root: &mut Root, label: &'static str, work: F, after_msg: &'static str)
where
    T: Send + 'static,
    F: FnOnce(&crate::api::Client) -> Result<T, crate::api::ApiError> + Send + 'static,
{
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    let _ = rune::task::spawn(label, move || {
        let res = work(&client);
        handle.update(move |root, tx| {
            match res {
                Ok(_) => {
                    root.app.toast(ToastKind::Info, after_msg);
                    reload(root);
                }
                Err(err) => {
                    root.app.toast(ToastKind::Warning, err.user_message());
                }
            }
            tx.request_poll();
        });
    });
}

fn run_gc(root: &mut Root) {
    if !ready(root) || !use_v2(root) || root.app.library.gc_running {
        return;
    }
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let Some(handle) = root.ui.handle.clone() else {
        return;
    };
    root.app.library.gc_running = true;
    let _ = rune::task::spawn("openo1-library-gc", move || {
        let res = artifacts::run_gc(&client);
        handle.update(move |root, tx| {
            root.app.library.gc_running = false;
            match res {
                Ok(report) => {
                    root.app.toast(
                        ToastKind::Info,
                        format!(
                            "已清理 {} 个未引用缓存，释放 {}",
                            report.deleted_blob_files,
                            tokens::human_bytes(report.reclaimed_bytes)
                        ),
                    );
                    reload(root);
                }
                Err(err) => {
                    root.app
                        .toast(ToastKind::Warning, format!("清理失败：{}", err.user_message()));
                }
            }
            tx.request_poll();
        });
    });
}

pub fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let lib = &root.app.library;
    let online = ready(root);
    let v2 = use_v2(root);

    let header = row()
        .w_full()
        .items_center()
        .gap(tokens::S2)
        .flex_wrap()
        .child(
            text("资料库")
                .font(tokens::title())
                .color(t.text)
                .grow(1.0),
        )
        .child(
            widgets::button(
                if lib.loading { "正在刷新…" } else { "刷新" },
                widgets::Tone::Secondary,
                reload,
            )
            .key("library-refresh")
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
        if v2 && let Some(usage) = &lib.usage {
            body = body.child(usage_bar(root, usage));
        }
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
                    .child(widgets::button("重试", widgets::Tone::Secondary, reload)),
            ));
        }
        let is_empty = if v2 {
            lib.entries.is_empty()
        } else {
            lib.items.is_empty()
        };
        if lib.loading && is_empty {
            body = body.child(widgets::caption("正在加载资料库…").role("status"));
        } else if is_empty && lib.error.is_none() {
            let title = if lib.only_archived {
                "没有已归档的文件"
            } else if !lib.query.is_empty() || lib.category != ArtifactCategory::All {
                "没有找到匹配的文件"
            } else {
                "资料库还是空的"
            };
            let detail = if lib.only_archived {
                "归档的文件会收纳在这里，随时可以恢复。"
            } else if !lib.query.is_empty() || lib.category != ArtifactCategory::All {
                "试试更换关键词或筛选条件。"
            } else {
                "在 Chat 或 Work 中加入的文件和图片会自动保存到这里。"
            };
            body = body.child(widgets::empty_state(title, detail));
        } else {
            let mut list = col().key("library-list").w_full().gap(tokens::S2);
            if v2 {
                for entry in &lib.entries {
                    list = list.child(entry_row(root, entry));
                }
            } else {
                for item in &lib.items {
                    list = list.child(artifact_row(root, item));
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
    let mut parts = vec![
        format!(
            "资料库托管 {}（{}）",
            usage.managed_entry_count,
            tokens::human_bytes(usage.managed_entry_bytes)
        ),
        format!(
            "本地引用 {}（{}）",
            usage.external_ref_count,
            tokens::human_bytes(usage.external_ref_bytes)
        ),
        format!("固定副本 {}", usage.pinned_fallback_count),
    ];
    if usage.internal_blob_count > 0 {
        parts.push(format!(
            "内部/历史缓存 {}（{}）",
            usage.internal_blob_count,
            tokens::human_bytes(usage.internal_blob_bytes)
        ));
    }
    parts.push(format!(
        "可清理 {}",
        tokens::human_bytes(usage.unreferenced_blob_bytes)
    ));
    let summary = parts.join("  ·  ");
    row()
        .key("library-usage-bar")
        .w_full()
        .items_center()
        .gap(tokens::S2)
        .px(tokens::S3)
        .py(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .flex_wrap()
        .child(
            text(summary)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_secondary)
                .grow(1.0)
                .wrap_anywhere(),
        )
        .child(
            widgets::button(
                if root.app.library.gc_running {
                    "正在清理…"
                } else {
                    "清理未引用缓存"
                },
                widgets::Tone::Ghost,
                run_gc,
            )
            .key("library-gc-btn")
            .h(26.0)
            .disabled(root.app.library.gc_running || usage.unreferenced_blob_count == 0),
        )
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
            .key("library-filter-all"),
        )
        .child(
            widgets::chip(
                "文档与代码",
                !lib.only_archived && lib.category == ArtifactCategory::Document,
                |root| set_filter(root, ArtifactCategory::Document, false),
            )
            .key("library-filter-document"),
        )
        .child(
            widgets::chip(
                "图片",
                !lib.only_archived && lib.category == ArtifactCategory::Image,
                |root| set_filter(root, ArtifactCategory::Image, false),
            )
            .key("library-filter-image"),
        )
        .child(
            widgets::chip("已归档", lib.only_archived, |root| {
                set_filter(root, ArtifactCategory::All, true)
            })
            .key("library-filter-archived"),
        );

    col().w_full().gap(tokens::S3).child(search_bar).child(filters)
}

fn badge(label: &str, warn: bool) -> El {
    let t = tokens::tokens();
    let fg = if warn { t.warn } else { t.text_secondary };
    row()
        .px(6.0)
        .py(2.0)
        .radius(6.0)
        .fill(t.sidebar_bg)
        .border(1.0, if warn { t.warn } else { t.separator })
        .child(text(label).font(tokens::caption()).color(fg))
}

fn submit_entry_rename(root: &mut Root, entry_id: String) {
    if root.ui.library_rename.is_composing() {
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
    root.app.library.renaming = None;
    let req = UpdateLibraryEntryRequest {
        display_name: Some(trimmed),
        archived: None,
    };
    run_library_action(
        root,
        "openo1-library-rename",
        move |c| artifacts::update_entry(c, &entry_id, &req),
        "已重命名",
    );
}

fn entry_row(root: &Root, entry: &LibraryEntry) -> El {
    let t = tokens::tokens();
    let name = entry.display_name.clone();
    let is_image = entry.mime_type.starts_with("image/");
    let is_external = entry.storage_mode == LibraryStorageMode::ExternalRef;
    let open_artifact_id = entry
        .artifact_id
        .clone()
        .or_else(|| entry.fallback_artifact_id.clone());
    let xref = entry.external_ref.as_ref();

    let thumb = if is_image
        && let Some(aid) = open_artifact_id.as_deref()
        && let Some(img) = root.ui.previews.get(aid)
    {
        el().size(44.0, 44.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .pixels_fit(img.pixels(), SurfaceFit::Fit)
    } else {
        el().size(44.0, 44.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .center()
            .child(icons::icon(
                if is_image { "capture" } else { "file" },
                18.0,
                t.text_secondary,
            ))
    };

    let mut badges = row().gap(tokens::S1).items_center().flex_wrap();
    badges = badges.child(badge(
        if is_external {
            "本地引用（仅本机）"
        } else {
            "托管副本"
        },
        false,
    ));
    if is_external && entry.fallback_artifact_id.is_some() {
        badges = badges.child(badge("已固定副本", false));
    }
    if let Some(x) = xref
        && let Some(label) = x.status.badge()
    {
        let warn = matches!(
            x.status,
            ExternalRefStatus::Missing
                | ExternalRefStatus::InRecycleBin
                | ExternalRefStatus::OfflineVolume
                | ExternalRefStatus::CloudPlaceholder
                | ExternalRefStatus::Modified
        );
        badges = badges.child(badge(label, warn));
    }

    let subtitle = match xref {
        Some(x) => format!(
            "{}  ·  {}  ·  {}  ·  {}",
            entry.mime_type,
            tokens::human_bytes(entry.byte_len),
            crate::platform::time::format_local(entry.updated_at_ms),
            x.canonical_path
        ),
        None => format!(
            "{}  ·  {}  ·  {}",
            entry.mime_type,
            tokens::human_bytes(entry.byte_len),
            crate::platform::time::format_local(entry.updated_at_ms)
        ),
    };

    let open_id_opt = open_artifact_id.clone();
    let open_name = name.clone();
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
                        "本地文件当前不可用，请点击「检查」或「重新定位」。",
                    );
                }
                _ => {
                    let op = root.app.next_operation();
                    editor::register(root, op, path.clone(), false, false);
                }
            }
        }
    };
    let open_fn_btn = open_fn.clone();

    let mut actions = row().gap(tokens::S1).items_center().flex_wrap();
    actions = actions.child(widgets::button("打开", widgets::Tone::Ghost, open_fn_btn).h(28.0));

    if let Some(save_id) = open_artifact_id.clone() {
        let save_name = crate::ui::message::sanitize_save_name(&name, "artifact");
        actions = actions.child(
            widgets::button_tx("另存为", widgets::Tone::Ghost, move |_root, tx: &mut Tx| {
                let art_id = save_id.clone();
                let options = rune::FileDialogOptions {
                    title: "另存为".into(),
                    file_name: Some(save_name.clone()),
                    ..Default::default()
                };
                tx.save_file(options, move |root: &mut Root, result, _| {
                    if let Ok(Some(dest)) = result {
                        adapter::download_artifact(root, art_id, dest);
                    } else if let Err(err) = result {
                        root.app.toast(
                            ToastKind::Warning,
                            format!("无法打开保存对话框：{err}"),
                        );
                    }
                });
            })
            .h(28.0),
        );
    }

    let is_renaming = root.app.library.renaming.as_deref() == Some(entry.id.as_str());
    if !is_renaming {
        let rename_id = entry.id.clone();
        let rename_initial = name.clone();
        actions = actions.child(
            widgets::button("重命名", widgets::Tone::Ghost, move |root| {
                root.app.library.confirm_delete = None;
                root.app.library.renaming = Some(rename_id.clone());
                root.ui.library_rename = rune::TextEdit::new(&rename_initial);
            })
            .h(28.0),
        );
    }

    if is_external && entry.fallback_artifact_id.is_none() {
        let pin_id = entry.id.clone();
        actions = actions.child(
            widgets::button("固定为独立副本", widgets::Tone::Ghost, move |root| {
                let eid = pin_id.clone();
                run_library_action(
                    root,
                    "openo1-library-pin",
                    move |c| artifacts::pin_entry(c, &eid),
                    "已固定为独立副本",
                );
            })
            .h(28.0),
        );
    }

    if let Some(x) = xref {
        let verify_id = x.id.clone();
        actions = actions.child(
            widgets::button("检查", widgets::Tone::Ghost, move |root| {
                let xid = verify_id.clone();
                run_library_action(
                    root,
                    "openo1-xref-verify",
                    move |c| artifacts::verify_external_ref(c, &xid, None),
                    "已完成文件定位检查",
                );
            })
            .h(28.0),
        );
        let relocate_id = x.id.clone();
        actions = actions.child(
            widgets::button_tx("重新定位", widgets::Tone::Ghost, move |_root, tx: &mut Tx| {
                let xid = relocate_id.clone();
                tx.open_file(
                    rune::FileDialogOptions {
                        title: "重新定位本地文件".into(),
                        ..Default::default()
                    },
                    move |root: &mut Root, result, _| {
                        if let Ok(Some(paths)) = result
                            && let Some(first) = paths.into_iter().next()
                        {
                            let path_str = first.to_string_lossy().into_owned();
                            let id = xid.clone();
                            run_library_action(
                                root,
                                "openo1-xref-relocate",
                                move |c| artifacts::relocate_external_ref(c, &id, &path_str),
                                "已更新本地引用路径",
                            );
                        }
                    },
                );
            })
            .h(28.0),
        );
    }

    let archive_id = entry.id.clone();
    let next_archived = !entry.archived;
    actions = actions.child(
        widgets::button(
            if entry.archived { "恢复" } else { "归档" },
            widgets::Tone::Ghost,
            move |root| {
                let eid = archive_id.clone();
                let req = UpdateLibraryEntryRequest {
                    display_name: None,
                    archived: Some(next_archived),
                };
                run_library_action(
                    root,
                    "openo1-library-archive",
                    move |c| artifacts::update_entry(c, &eid, &req),
                    if next_archived {
                        "已归档"
                    } else {
                        "已恢复"
                    },
                );
            },
        )
        .h(28.0),
    );

    let confirming_delete = root.app.library.confirm_delete.as_deref() == Some(entry.id.as_str());
    if confirming_delete {
        let confirm_id = entry.id.clone();
        let pure_external = is_external && entry.fallback_artifact_id.is_none() && entry.artifact_id.is_none();
        actions = actions.child(
            widgets::button("确认删除", widgets::Tone::Danger, move |root| {
                let eid = confirm_id.clone();
                root.app.library.confirm_delete = None;
                let Some(client) = root.app.client.clone() else {
                    return;
                };
                let Some(handle) = root.ui.handle.clone() else {
                    return;
                };
                let _ = rune::task::spawn("openo1-library-delete", move || {
                    let res = artifacts::delete_entry(&client, &eid);
                    handle.update(move |root, tx| {
                        match res {
                            Ok(resp) => {
                                let msg = if resp.gc.deleted_blob_files > 0 {
                                    format!(
                                        "已从资料库移除，并释放 {}",
                                        tokens::human_bytes(resp.gc.reclaimed_bytes)
                                    )
                                } else if pure_external {
                                    "已从资料库移除本地引用（本机原文件未受影响）".to_owned()
                                } else {
                                    "已从资料库移除（历史会话仍引用或仍在保护期内，底层文件已保留）"
                                        .to_owned()
                                };
                                root.app.toast(ToastKind::Info, msg);
                                reload(root);
                            }
                            Err(err) => {
                                root.app.toast(ToastKind::Warning, err.user_message());
                            }
                        }
                        tx.request_poll();
                    });
                });
            })
            .h(28.0),
        );
        actions = actions.child(
            widgets::button("取消", widgets::Tone::Ghost, |root| {
                root.app.library.confirm_delete = None;
            })
            .h(28.0),
        );
    } else {
        let delete_id = entry.id.clone();
        actions = actions.child(
            widgets::button("删除", widgets::Tone::Ghost, move |root| {
                root.app.library.renaming = None;
                root.app.library.confirm_delete = Some(delete_id.clone());
            })
            .h(28.0),
        );
    }

    let title_block = if is_renaming {
        let submit_id = entry.id.clone();
        let save_id = entry.id.clone();
        row()
            .w_full()
            .min_w(0.0)
            .gap(tokens::S1)
            .items_center()
            .child(
                text_input(&root.ui.library_rename, tokens::body())
                    .single_line()
                    .key(format!("library-rename-input-{}", entry.id))
                    .label("重命名资料库条目")
                    .color(t.text)
                    .grow(1.0)
                    .min_w(120.0)
                    .h(28.0)
                    .px(tokens::S2)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.bg)
                    .border(1.0, t.separator)
                    .on_edit(|root: &mut Root| &mut root.ui.library_rename)
                    .on_submit(move |root: &mut Root, _| submit_entry_rename(root, submit_id.clone())),
            )
            .child(
                widgets::button("保存", widgets::Tone::Primary, move |root| {
                    submit_entry_rename(root, save_id.clone());
                })
                .h(26.0),
            )
            .child(
                widgets::button("取消", widgets::Tone::Ghost, |root| {
                    root.app.library.renaming = None;
                })
                .h(26.0),
            )
    } else {
        row().w_full().min_w(0.0).child(
            text(name.clone())
                .font(tokens::body())
                .color(t.text)
                .min_w(0.0)
                .truncate_middle()
                .help(name.clone()),
        )
    };

    let info_col = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(title_block)
        .child(badges)
        .child(
            text(subtitle)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary)
                .min_w(0.0)
                .truncate_middle(),
        );

    let main_section = if is_renaming {
        row()
            .grow(1.0)
            .min_w(200.0)
            .gap(tokens::S3)
            .items_center()
            .child(thumb)
            .child(info_col)
    } else {
        row()
            .role("button")
            .label(format!("打开 {name}"))
            .focusable(true)
            .grow(1.0)
            .min_w(200.0)
            .gap(tokens::S3)
            .items_center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .child(thumb)
            .child(info_col)
            .on_press(open_fn)
    };

    row()
        .key(format!("library-entry-{}", entry.id))
        .w_full()
        .min_w(0.0)
        .padding(10.0)
        .gap(tokens::S3)
        .items_center()
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .flex_wrap()
        .child(main_section)
        .child(actions)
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

fn artifact_row(root: &Root, item: &ArtifactMetadata) -> El {
    let t = tokens::tokens();
    let name = display_name(item);
    let is_image = item.mime_type.starts_with("image/");
    let updating = root.app.library.updating.contains(&item.artifact_id);

    let thumb = if is_image && let Some(img) = root.ui.previews.get(&item.artifact_id) {
        el().size(44.0, 44.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .pixels_fit(img.pixels(), SurfaceFit::Fit)
    } else {
        el().size(44.0, 44.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .center()
            .child(icons::icon(
                if is_image { "capture" } else { "file" },
                18.0,
                t.text_secondary,
            ))
    };

    let open_req = editor::ArtifactOpenRequest {
        artifact_id: item.artifact_id.clone(),
        name: name.clone(),
        mime_type: item.mime_type.clone(),
        byte_len: item.byte_len,
    };
    let open_req_btn = open_req.clone();
    let save_id = item.artifact_id.clone();
    let save_name = crate::ui::message::sanitize_save_name(&name, "artifact");
    let archive_id = item.artifact_id.clone();
    let next_archived = !item.archived;
    let subtitle = format!(
        "{}  ·  {}  ·  {}",
        item.mime_type,
        tokens::human_bytes(item.byte_len),
        crate::platform::time::format_local(added_at_ms(item))
    );

    row()
        .key(format!("library-item-{}", item.artifact_id))
        .w_full()
        .min_w(0.0)
        .padding(10.0)
        .gap(tokens::S3)
        .items_center()
        .radius(10.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row()
                .role("button")
                .label(format!("打开 {name}"))
                .focusable(true)
                .grow(1.0)
                .min_w(0.0)
                .gap(tokens::S3)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .press(t.press_overlay)
                .child(thumb)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(name.clone())
                                .font(tokens::body())
                                .color(t.text)
                                .min_w(0.0)
                                .truncate_middle()
                                .help(name),
                        )
                        .child(
                            text(subtitle)
                                .font(tokens::tabular(tokens::caption()))
                                .color(t.text_tertiary)
                                .min_w(0.0)
                                .truncate(),
                        ),
                )
                .on_press(move |root: &mut Root| {
                    editor::open_artifact(root, open_req.clone());
                }),
        )
        .child(
            row()
                .gap(tokens::S1)
                .items_center()
                .child(
                    widgets::button("打开", widgets::Tone::Ghost, move |root| {
                        editor::open_artifact(root, open_req_btn.clone());
                    })
                    .h(28.0),
                )
                .child(
                    widgets::button_tx("另存为", widgets::Tone::Ghost, move |_root, tx: &mut Tx| {
                        let art_id = save_id.clone();
                        let options = rune::FileDialogOptions {
                            title: "另存为".into(),
                            file_name: Some(save_name.clone()),
                            ..Default::default()
                        };
                        tx.save_file(options, move |root: &mut Root, result, _| {
                            if let Ok(Some(dest)) = result {
                                adapter::download_artifact(root, art_id, dest);
                            } else if let Err(err) = result {
                                root.app.toast(
                                    crate::app::ToastKind::Warning,
                                    format!("无法打开保存对话框：{err}"),
                                );
                            }
                        });
                    })
                    .h(28.0),
                )
                .child(
                    widgets::button(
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
                    .h(28.0)
                    .disabled(updating),
                ),
        )
}
