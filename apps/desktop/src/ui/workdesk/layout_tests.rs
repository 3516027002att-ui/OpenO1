use super::*;
use crate::api::dto::{
    HealthResponse, ModelProviderView, StoredProviderDialect, WorkDetailResponse,
};
use crate::app::RightTab;
use crate::ui::scenes;
use rune::{Env, Runtime};

pub(super) fn headless(test: fn()) {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap_or_else(|err| std::panic::resume_unwind(err));
}

pub(super) fn settle(rt: &mut Runtime<Root>) {
    rt.frame(1.0 / 60.0);
    rt.settle_all();
    rt.frame(1.0 / 60.0);
}

pub(super) fn work_root(screen: Screen) -> Root {
    let mut root = Root::new();
    scenes::shell(&mut root);
    root.app.works.list = root.app.preview.take().unwrap().works;
    root.app.nav.screen = screen;
    root.app.nav.right_tab = RightTab::Work;
    root.app.prefs.right_collapsed = false;
    root
}

#[test]
fn task_overview_tracks_the_selected_approval_and_stops_live_indicators_offline() {
    headless(|| {
        let mut root = Root::new();
        scenes::shell(&mut root);
        let scene = root.app.preview.take().unwrap();
        let mut task = scene.works[0].clone();
        task.title = "复核归一化与同名检索结果的边界条件".repeat(3);
        let mut unrelated = scene.approvals[0].clone();
        unrelated.work_id = Some("sibling".into());
        unrelated.approval_id = "sibling-approval".into();
        unrelated.reason = "另一项任务的审批".into();
        root.app.approvals = vec![unrelated, scene.approvals[0].clone()];
        root.app.works.selected = Some(task.id.clone());
        root.app.works.detail = Some(task);
        root.app.conn.phase = ConnPhase::Ready;
        root.app.client = Some(crate::api::Client::new(
            "http://localhost".into(),
            "fixture".into(),
        ));
        root.app.nav.screen = Screen::Chat;
        root.app.nav.right_tab = RightTab::Work;
        root.app.prefs.right_collapsed = false;
        let mut rt = Runtime::new(
            root,
            |root, cx| conversation::panel_view(root, cx.window_width(), cx.window_height(), true),
            (320.0, 540.0),
            Env::new(false, 1.5),
        );
        settle(&mut rt);
        let stream_y = rt.presented(conversation::PANEL_SCROLL).unwrap().0[1];
        let [_, y, _, h] = rt.presented("work-see-approval").unwrap().0;
        assert!(y + h <= stream_y, "审批入口必须在时间线之前");
        assert!(rt.elements().iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|s| s.contains("将修改写入工作区"))
        }));
        assert!(
            !rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("另一项任务的审批"))
        );
        assert!(
            rt.overflow_warnings().is_empty(),
            "{:?}",
            rt.overflow_warnings()
        );
        rt.click("work-see-approval");
        assert_eq!(rt.state.app.nav.right_tab, RightTab::Approvals);
        rt.update(|root, _| {
            root.app.nav.right_tab = RightTab::Work;
            root.app.approvals.clear();
            root.app.conn.phase = ConnPhase::Offline;
        });
        settle(&mut rt);
        assert!(rt.presented("work-see-approval").is_none());
        assert!(rt.presented("work-live-elapsed").is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|s| s.contains("上次状态")))
        );
        assert!(
            rt.overflow_warnings().is_empty(),
            "{:?}",
            rt.overflow_warnings()
        );
    });
}

#[test]
fn task_timeline_preserves_phase_boundaries_and_failures_after_resume() {
    use crate::api::dto::{WorkHistoryEvent, WorkHistoryKind as Kind, WorkHistoryPage};
    headless(|| {
        let mut root = work_root(Screen::Work);
        let now = crate::app::state::now_ms();
        let mut work = root.app.works.list[0].clone();
        work.created_at_ms = now - 180_000;
        root.app.works.selected = Some(work.id.clone());
        root.app.works.detail = Some(work.clone());
        root.ui.workspace.conversation = true;
        root.app.prefs.right_collapsed = true;
        root.app.conn.phase = ConnPhase::Ready;
        root.app.client = Some(crate::api::Client::new(
            "http://localhost".into(),
            "fixture".into(),
        ));
        let event = |seq, elapsed, kind| WorkHistoryEvent {
            seq,
            ts_ms: now - elapsed,
            worker_id: None,
            kind,
        };
        let page = WorkHistoryPage {
            work_id: work.id,
            next_before: None,
            events: vec![
                event(
                    1,
                    120_000,
                    Kind::State {
                        status: "running".into(),
                    },
                ),
                event(
                    2,
                    100_000,
                    Kind::State {
                        status: "paused".into(),
                    },
                ),
                event(
                    3,
                    20_000,
                    Kind::State {
                        status: "running".into(),
                    },
                ),
                event(
                    4,
                    18_000,
                    Kind::Phase {
                        phase: "planning".into(),
                    },
                ),
                event(
                    5,
                    16_000,
                    Kind::ToolCall {
                        name: "read_file".into(),
                        success: true,
                        duration_ms: 15,
                    },
                ),
                event(
                    6,
                    12_000,
                    Kind::Phase {
                        phase: "verify".into(),
                    },
                ),
                event(
                    7,
                    8_000,
                    Kind::ToolCall {
                        name: "exec_command".into(),
                        success: false,
                        duration_ms: 30,
                    },
                ),
                event(8, 4_000, Kind::Verification { passed: false }),
                event(
                    9,
                    2_000,
                    Kind::AgentMessage {
                        role: Some("milestone".into()),
                        message: "[blocked] 发现解析器回归".into(),
                    },
                ),
            ],
        };
        root.ui.workspace.history = conversation::History::with_page(&root, page);
        let mut rt = Runtime::new(
            root,
            |root, cx| conversation::view(root, cx.window_width(), cx.window_height()),
            (460.0, 620.0),
            Env::new(false, 1.0),
        );
        settle(&mut rt);
        let selection = rt.state.app.works.selection_generation();
        let caption = format!("work-disclosure-{selection}-6");
        assert!(
            rt.presented(&format!("work-disclosure-{selection}-4"))
                .is_some()
        );
        assert!(rt.presented(&caption).is_some());
        let has = |rt: &Runtime<Root>, s: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|text| text.contains(s)))
        };
        assert!(has(&rt, "本次运行") && !has(&rt, "2 分"));
        assert!(has(&rt, "核验未通过，另有 1 项异常") && has(&rt, "发现解析器回归"));
        rt.click(&caption);
        settle(&mut rt);
        assert!(rt.presented(&format!("work-step-{selection}-7")).is_some());
        assert!(rt.presented(&format!("work-step-{selection}-5")).is_none());
        rt.update(|root, _| root.app.conn.phase = ConnPhase::Offline);
        settle(&mut rt);
        assert!(rt.presented("work-live-elapsed").is_none());
        assert!(
            rt.overflow_warnings().is_empty(),
            "{:?}",
            rt.overflow_warnings()
        );
        rt.update(|root, _| {
            root.app.conn.phase = ConnPhase::Ready;
            let work = root.app.works.detail.as_mut().unwrap();
            work.status = WorkStatus::Completed;
            work.result = Some(serde_json::json!({"worked_ms": 27}));
            let report = "重连后保留了任务选择和未发送的补充指令。\n\n".repeat(48);
            work.summary = Some(report.clone());
            let page = WorkHistoryPage {
                work_id: work.id.clone(),
                next_before: None,
                events: vec![
                    event(
                        10,
                        1000,
                        Kind::AgentMessage {
                            message: report,
                            role: None,
                        },
                    ),
                    event(
                        11,
                        500,
                        Kind::AgentMessage {
                            message: "保存记录".into(),
                            role: Some("note".into()),
                        },
                    ),
                    event(
                        12,
                        0,
                        Kind::State {
                            status: "completed".into(),
                        },
                    ),
                ],
            };
            root.ui.workspace.history = conversation::History::with_page(root, page);
        });
        settle(&mut rt);
        assert!(rt.presented("work-worked-elapsed").is_none());
        assert!(rt.presented("work:work_preview").is_some());
        assert!(rt.presented("work:work_preview/message/10").is_none());
    });
}

fn long_model(root: &mut Root) {
    let model_id = "reasoning-model-".repeat(12);
    root.app.models.providers.push(ModelProviderView {
        id: "fixture".into(),
        name: "模型".into(),
        kind: Default::default(),
        dialect: StoredProviderDialect::OpenAiResponses,
        auth_mode: crate::api::dto::AuthMode::Bearer,
        base_url: "http://localhost".into(),
        default_model: model_id.clone(),
        models: vec![],
        supports_vision: false,
        supports_reasoning: true,
        supports_tools: true,
        has_api_key: true,
        api_key_hint: None,
        extra_headers: Default::default(),
        search_config: Default::default(),
        model_profiles: Vec::new(),
        enabled: true,
        created_at_ms: 0,
        updated_at_ms: 0,
    });
    root.ui.workspace.model_override = Some(WorkModelSelection {
        provider_id: "fixture".into(),
        model_id,
    });
    root.ui.workspace.effort = Some(ReasoningEffort::Max);
}

#[test]
fn single_summary_opens_by_id_only_once_and_respects_the_list() {
    let mut root = work_root(Screen::Chat);
    root.app.works.list[0].compact = true;
    root.app.works.list[0].status = WorkStatus::Completed;
    assert!(!sync_panel_selection(&mut root));
    root.app.conn.phase = ConnPhase::Ready;
    root.app.client = Some(crate::api::Client::new(
        "http://localhost".into(),
        "fixture".into(),
    ));
    root.app.works.next_after_id = Some("next".into());
    assert!(!sync_panel_selection(&mut root));
    root.app.works.next_after_id = None;
    root.app.works.loading = true;
    assert!(!sync_panel_selection(&mut root));
    root.app.works.loading = false;
    root.app.works.error = Some("failed".into());
    assert!(!sync_panel_selection(&mut root));
    root.app.works.error = None;
    root.ui.workspace.list_for = Some(root.app.works.selection_generation());
    assert!(!sync_panel_selection(&mut root));
    root.ui.workspace.list_for = None;
    root.app.works.detail_failed = true;
    assert!(!sync_panel_selection(&mut root));
    root.app.works.detail_failed = false;
    assert!(sync_panel_selection(&mut root));
    assert_eq!(root.app.works.selected.as_deref(), Some("work_preview"));
    // Headless runtimes have no AppHandle. LoadWork settles immediately as an error.
    assert!(root.app.works.detail_failed);
    assert!(root.app.selected_work().is_none());
    assert!(!sync_panel_selection(&mut root));
    assert_eq!(root.app.nav.screen, Screen::Chat);
    let mut detail = root.app.works.list[0].clone();
    detail.compact = false;
    crate::app::apply::work_detail(
        &mut root.app,
        Ok(WorkDetailResponse {
            work: detail,
            independent_workflow: None,
            pending_approvals: vec![],
            context_stats: None,
        }),
    );
    assert!(in_panel_conversation(&root));
    root.ui.workspace.list_for = Some(root.app.works.selection_generation());
    assert!(!in_panel_conversation(&root));
    assert!(!sync_panel_selection(&mut root));
}

#[test]
fn task_drop_stays_a_candidate_until_explicitly_added_from_each_entry_point() {
    headless(|| {
        for (screen, panel, entry) in [
            (Screen::Work, true, "panel-work-row-work_preview"),
            (Screen::Chat, true, "panel-work-row-work_preview"),
            (Screen::Work, false, "work-work_preview"),
            (Screen::Work, false, "sidebar-work-work_preview"),
        ] {
            let mut root = work_root(screen);
            root.app.prefs.right_collapsed = !panel;
            root.app.health = Some(HealthResponse {
                work_permissions: true,
                ..Default::default()
            });
            root.app.works.list[0].permission_revision = Some(1);
            root.app.works.list[0].permission_tier = Some(PermissionTier::Restricted);
            root.app.works.list[0].max_permission_tier = Some(PermissionTier::FullAccess);
            let mut other = root.app.works.list[0].clone();
            other.id = "other".into();
            root.app.works.list.push(other);
            let mut rt = Runtime::new(root, shell::view, (1280.0, 820.0), Env::new(false, 1.0));
            settle(&mut rt);
            rt.click(entry);
            settle(&mut rt);
            let selection = rt.state.app.works.selection_generation();
            let [x, y, w, h] = rt
                .presented(&format!("inject-message-{selection}"))
                .unwrap()
                .0;
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
            let point = Some((x + w / 2.0, y + h / 2.0));
            rt.drag_files(vec![path.clone()], point);
            settle(&mut rt);
            assert!(
                rt.elements()
                    .iter()
                    .any(|e| e.text.as_deref() == Some("补充给 · 解析器优化"))
            );
            rt.drop_files(vec![path], point);
            settle(&mut rt);
            let draft = &rt.state.app.works.injections.active;
            assert_eq!(draft.uploads.len(), 1, "{screen:?}, entry={entry}");
            assert!(draft.files.is_empty());
            assert!(!rt.state.app.injection_sending());
            assert!(rt.state.app.work_attachments.is_empty());
            assert!(rt.state.app.composer.attachments.is_empty());
            assert_eq!(in_panel_conversation(&rt.state), panel);
            assert_eq!(in_conversation(&rt.state), !panel);
            assert!(rt.presented("overlay-file-drag").is_none());
            assert!(
                rt.presented(&format!("inject-upload-{}", draft.uploads[0].draft_id))
                    .is_some()
            );
            let id = draft.uploads[0].draft_id;
            rt.update(|root, _| {
                let file = &mut root.app.works.injections.active.uploads[0];
                file.artifact_id = Some("artifact".into());
                file.uploading = false;
            });
            settle(&mut rt);
            assert!(rt.state.app.works.injections.active.request("").is_none());
            rt.click(&format!("inject-add-{id}"));
            settle(&mut rt);
            let request = rt.state.app.works.injections.active.request("").unwrap();
            assert_eq!(request.artifact_ids, ["artifact"]);
            assert!(!rt.state.app.injection_sending());
            assert!(
                rt.overflow_warnings().is_empty(),
                "{:?}",
                rt.overflow_warnings()
            );
            if panel {
                rt.set_viewport(tokens::WINDOW_MIN, 1.5);
                settle(&mut rt);
                let permission = rt.presented("task-permission-work_preview").unwrap().0;
                assert!(permission[2] >= 96.0, "permission: {permission:?}");
                assert!(
                    rt.overflow_warnings().is_empty(),
                    "{:?}",
                    rt.overflow_warnings()
                );
            }
        }
    });
}

#[test]
fn main_draft_remains_a_separate_drop_target_when_work_is_docked() {
    headless(|| {
        for (screen, field) in [(Screen::Chat, "composer"), (Screen::Work, "new-work-form")] {
            let mut root = work_root(screen);
            shell::open_work_in_panel(&mut root, "work_preview");
            let mut rt = Runtime::new(root, shell::view, tokens::WINDOW_SIZE, Env::new(false, 1.0));
            settle(&mut rt);
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
            rt.drop_files(vec![path.clone()], None);
            settle(&mut rt);
            assert!(rt.state.app.composer.attachments.is_empty());
            assert!(rt.state.app.work_attachments.is_empty());
            let [x, y, w, h] = rt.presented(field).unwrap().0;
            rt.drop_files(vec![path], Some((x + w / 2.0, y + h / 2.0)));
            settle(&mut rt);
            assert!(rt.state.app.works.injections.active.uploads.is_empty());
            assert_eq!(
                rt.state.app.composer.attachments.len(),
                usize::from(screen == Screen::Chat)
            );
            assert_eq!(
                crate::ui::editor::work_files(&rt.state).len(),
                usize::from(screen == Screen::Work)
            );
            if screen == Screen::Work {
                let selection = rt.state.app.works.selection_generation();
                let [x, y, w, h] = rt
                    .presented(&format!("inject-message-{selection}"))
                    .unwrap()
                    .0;
                rt.drop_files(
                    vec!["supplement.txt".into()],
                    Some((x + w / 2.0, y + h / 2.0)),
                );
                settle(&mut rt);
                assert_eq!(
                    rt.state.app.works.injections.active.uploads[0].name,
                    "supplement.txt"
                );
                assert_eq!(crate::ui::editor::work_files(&rt.state).len(), 1);
            }
        }
    });
}

#[test]
fn chat_keyboard_hint_distinguishes_the_live_model_from_the_default() {
    headless(|| {
        let mut root = work_root(Screen::Chat);
        long_model(&mut root);
        let default = root.app.models.providers[0].default_model.clone();
        let live = "different-host/long-reasoning-model-2026";
        root.app.chat.chat_id = Some("active".into());
        root.app.chat.live = Some(crate::app::state::LiveTurn {
            active: true,
            model: Some(live.into()),
            ..Default::default()
        });
        let mut rt = Runtime::new(root, shell::view, (1100.0, 710.0), Env::new(false, 1.5));
        settle(&mut rt);
        rt.update(|_, tx| tx.focus("composer-model", true));
        settle(&mut rt);
        let (help, _) = rt.help_tooltip().expect("model help on keyboard focus");
        assert!(help.contains(live) && help.contains(&default), "{help}");
        assert!(rt.presented("composer-model").unwrap().0[2] >= 96.0);
        assert!(
            rt.overflow_warnings().is_empty(),
            "{:?}",
            rt.overflow_warnings()
        );
    });
}

#[test]
fn narrow_launch_keeps_long_model_text_and_permission_visible() {
    headless(|| {
        let mut root = work_root(Screen::Work);
        root.app.health = Some(HealthResponse {
            work_permissions: true,
            ..Default::default()
        });
        long_model(&mut root);
        root.ui.workspace.tier_override = Some(Tier::Workflow);
        root.ui.workspace.permission_override = Some(PermissionTier::Restricted);
        let mut rt = Runtime::new(
            root,
            |root, cx| footer(root, cx.window_width()),
            (498.0, 100.0),
            Env::new(false, 1.0),
        );
        for width in [498.0, 402.0, 532.0, 660.0] {
            rt.set_viewport((width, 100.0), 1.5);
            settle(&mut rt);
            let model = rt.presented("work-model").unwrap().0;
            assert!(model[2] >= 92.0, "model {model:?} at {width}");
            assert!(
                rt.elements()
                    .iter()
                    .any(|e| e.text.as_deref() == Some("项目内修改"))
            );
            assert!(
                rt.overflow_warnings().is_empty(),
                "{:?}",
                rt.overflow_warnings()
            );
        }
    });
}

#[test]
fn launch_permissions_remain_readable_and_writing_widths_never_shrink() {
    headless(|| {
        let mut root = work_root(Screen::Work);
        root.app.health = Some(HealthResponse {
            work_permissions: true,
            ..Default::default()
        });
        long_model(&mut root);
        let mut rt = Runtime::new(root, shell::view, tokens::WINDOW_MIN, Env::new(false, 1.0));
        for (tier, mode, scale) in [
            (PermissionTier::Restricted, Tier::Standard, 1.0),
            (PermissionTier::ReadOnly, Tier::Boost, 1.5),
            (PermissionTier::FullAccess, Tier::Workflow, 1.5),
        ] {
            rt.update(|root, _| {
                root.ui.workspace.permission_override = Some(tier);
                root.ui.workspace.tier_override = Some(mode);
                root.ui.workspace.boost_route =
                    (mode == Tier::Boost).then_some(BoostRoute::MathProver);
            });
            let mut last = 0.0;
            for width in [
                1100.0, 1280.0, 1321.0, 1322.0, 1324.0, 1325.0, 1371.0, 1372.0, 1600.0,
            ] {
                rt.set_viewport((width, 820.0), scale);
                settle(&mut rt);
                let label = permissions::label(tier);
                let text = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.text.as_deref() == Some(label))
                    .unwrap();
                assert!(
                    text.rect[2] >= 12.9 * label.chars().count() as f32,
                    "{label} at {width}"
                );
                let [left, top, w, h] = rt.presented("work-launch").unwrap().0;
                for key in ["work-permission", "work-model", "work-effort", "start-work"] {
                    let [x, y, cw, ch] = rt.presented(key).unwrap().0;
                    assert!(
                        x >= left - 1.0
                            && y >= top - 1.0
                            && x + cw <= left + w + 1.0
                            && y + ch <= top + h + 1.0,
                        "{key} at {width}"
                    );
                }
                let current = rt.presented("new-work-form").unwrap().0[2];
                assert!(current >= last, "{last} -> {current} at {width}");
                last = current;
                assert!(
                    rt.overflow_warnings().is_empty(),
                    "{:?}",
                    rt.overflow_warnings()
                );
            }
        }
        rt.set_viewport((1100.0, 640.0), 1.5);
        settle(&mut rt);
        assert!(rt.presented("work-launch").unwrap().0[3] > 60.0);
        rt.click("work-permission");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("work-permission-menu").unwrap().0;
        let [left, top, sw, sh] = rt.presented("work-home").unwrap().0;
        assert!(x >= left && y >= top && x + w <= left + sw && y + h <= top + sh);
        rt.update(|root, _| {
            root.ui.workspace.close_menu();
            root.app.nav.screen = Screen::Chat;
        });
        let mut last = 0.0;
        for width in [1324.0, 1325.0] {
            rt.set_viewport((width, 820.0), 1.0);
            settle(&mut rt);
            let current = rt.presented("composer").unwrap().0[2];
            assert!(current >= last, "{last} -> {current} at {width}");
            last = current;
        }
    });
}
