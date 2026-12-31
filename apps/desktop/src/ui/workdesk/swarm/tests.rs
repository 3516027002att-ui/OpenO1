use super::*;
use crate::api::dto::{HealthResponse, WorkerControlAction as Action};
use crate::app::{ConnPhase, RightTab, Screen};
use crate::ui::workdesk::{
    conversation,
    layout_tests::{headless, settle, work_root},
};
use crate::ui::{editor, shell};
use openo1_protocol::{SwarmEdge, SwarmMember, SwarmPost, SwarmPostKind, SwarmState};
use rune::{Env, Runtime, TextEdit};

fn board(work_id: &str) -> SwarmBoard {
    let mut state = SwarmState::empty(work_id.into());
    state.phase = SwarmPhase::Working;
    state.revision = 8;
    state.head_seq = 2;
    state.members = [
        "sources",
        "verifier",
        "coordinator",
        "w_investigator_r0_abc",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, name)| SwarmMember {
        name: name.to_owned(),
        title: (i == 3).then(|| "材料复核".to_owned()),
        role: [
            SwarmRole::Worker,
            SwarmRole::Verifier,
            SwarmRole::Coordinator,
            SwarmRole::Worker,
        ][i],
        brief: "交叉检查引用的来源和发布日期".into(),
        status: SwarmMemberStatus::Working,
        model: Some("debug-model-name".into()),
        worker_id: (i != 2).then(|| name.to_owned()),
        last_read_seq: 1,
        last_post_seq: 2,
        summary: Some(r#"{"worker_id":"worker_974","summary":"找到需要核对的材料"}"#.into()),
        round: 1,
        updated_at_ms: 12,
    })
    .collect();
    state.edges = vec![
        SwarmEdge {
            from: "coordinator".into(),
            to: "verifier".into(),
            count: 1,
        },
        SwarmEdge {
            from: "verifier".into(),
            to: "coordinator".into(),
            count: 1,
        },
    ];
    SwarmBoard {
        state,
        posts: vec![
            SwarmPost {
                seq: 1,
                ts_ms: 11,
                sender: "coordinator".into(),
                recipients: vec!["verifier".into()],
                kind: SwarmPostKind::Brief,
                body: "交叉检查引用 #89".into(),
                reply_to: None,
            },
            SwarmPost {
                seq: 2,
                ts_ms: 12,
                sender: "verifier".into(),
                recipients: vec!["coordinator".into()],
                kind: SwarmPostKind::Report,
                body: "有两处引用需要确认。".repeat(48),
                reply_to: Some(1),
            },
        ],
        next_before: None,
    }
}

#[test]
fn member_portraits_survive_status_changes_and_roster_collisions() {
    let mut state = board("w").state;
    let mut palette = avatar::Palette::default();
    let mut known = Vec::new();
    loop {
        palette.assign(&state);
        let mut faces = Vec::new();
        for member in &state.members {
            let face = palette.lookup(&state, &member.name);
            assert!(!faces.contains(&face), "{}", member.name);
            faces.push(face);
        }
        assert!(faces.starts_with(&known));
        if faces.len() == openo1_protocol::SWARM_MAX_MEMBERS {
            break;
        }
        known = faces;
        state.members[0].status = Status::Completed;
        let mut worker = state.members[0].clone();
        worker.name = format!("sources-{:05b}", known.len());
        state.members.push(worker);
    }
}

#[test]
fn swarm_page_uses_exclusive_work_local_sequences_and_known_participants() {
    let mut page = board("w");
    page.state.head_seq = 35;
    assert!(works::valid_board(&page, "w", Some(3)));
    assert!(!works::valid_board(&page, "other", Some(3)));
    assert!(!works::valid_board(&page, "w", Some(2)));
    assert!(!works::valid_board(&page, "w", None));
    page.next_before = Some(1);
    assert!(!works::valid_board(&page, "w", Some(3)));
    page.next_before = None;
    page.posts[1].recipients[0] = "other-worker".into();
    assert!(!works::valid_board(&page, "w", Some(3)));
    page.posts[1].recipients = vec!["sources".into(), "sources".into()];
    assert!(!works::valid_board(&page, "w", Some(3)));
    page.posts[1].recipients.pop();
    page.state.members[1].role = SwarmRole::Worker;
    assert!(!works::valid_board(&page, "w", Some(3)));
    page.state.members[1].role = SwarmRole::Verifier;
    page.state.members[2].worker_id = Some("coordinator".into());
    assert!(!works::valid_board(&page, "w", Some(3)));
}

#[test]
fn swarm_board_discards_old_connections_and_preserves_the_page_during_a_refresh() {
    let old = Scope {
        daemon: 1,
        stream: 2,
        resync: 1,
        selection: 2,
    };
    let now = Scope { stream: 3, ..old };
    let mut ui = SwarmUi::default();
    ui.bind(old, "w");
    let page = |lo: u64, hi: u64, head: u64| {
        let mut b = board("w");
        b.state.revision = 10 + head;
        b.state.head_seq = head;
        b.next_before = (lo > 1).then_some(lo);
        let mut post = b.posts[0].clone();
        b.posts = (lo..=hi)
            .map(|seq| {
                post.seq = seq;
                post.clone()
            })
            .collect();
        b
    };
    ui.pending = true;
    ui.accept(old, "w", None, 8, Some(page(3, 4, 4)));
    ui.tab = Tab::Posts;
    ui.bind(now, "w");
    ui.pending = true;
    ui.accept(old, "w", None, 8, Some(page(2, 5, 5)));
    assert!(ui.pending && ui.stale);
    ui.accept(now, "w", None, 14, Some(page(3, 4, 4)));
    assert!(!ui.stale);
    ui.pending = true;
    ui.accept(now, "w", Some(3), 14, Some(page(1, 2, 5)));
    assert!(ui.stale);
    assert_eq!(ui.revision(), 14);
    assert_eq!(ui.board.as_deref().unwrap().posts.len(), 4);
    ui.pending = true;
    ui.accept(now, "w", None, 15, Some(page(4, 5, 5)));
    assert!(!ui.stale);
    let current = ui.board.as_deref().unwrap();
    assert_eq!(
        current.posts.iter().map(|p| p.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(current.next_before, None);
    ui.pending = true;
    ui.accept(now, "w", None, 15, Some(page(3, 4, 4)));
    assert!(ui.failed);
    assert_eq!(ui.revision(), 15);
    ui.bind(now, "other");
    assert!(ui.board.is_none());
    assert_eq!(ui.tab, Tab::Overview);
}

#[test]
fn swarm_navigation_keeps_the_draft_and_blocks_stale_targets() {
    headless(|| {
        let mut root = work_root(Screen::Work);
        let mut work = root.app.works.list[0].clone();
        work.execution_tier = Tier::Swarm;
        work.status = WorkStatus::Running;
        let id = &work.id;
        root.app.works.selected = Some(id.clone());
        root.app.works.detail = Some(work.clone());
        root.ui.workspace.conversation = true;
        root.app.conn.phase = ConnPhase::Ready;
        root.app.health = Some(HealthResponse {
            work_swarm: true,
            ..Default::default()
        });
        root.app.client = Some(crate::api::Client::new(
            "http://localhost".into(),
            "fixture".into(),
        ));
        root.bind_injection();
        root.ui.inject_message = TextEdit::new("保留草稿");
        let scope = Scope::current(&root);
        edit(&mut root).bind(scope, id);
        edit(&mut root).pending = true;
        edit(&mut root).accept(scope, id, None, 8, Some(board(id)));
        assert!(target(&root, "coordinator").is_none());
        assert!(can_control(&root, "sources", &Action::Pause));
        assert!(!can_control(&root, "sources", &Action::Resume));
        let mut rt = Runtime::new(root, shell::view, (1280.0, 800.0), Env::new(false, 1.0));
        settle(&mut rt);
        for key in [
            "swarm-panel",
            "swarm-toggle",
            "workspace-swarm",
            "work-workers",
        ] {
            assert!(rt.presented(key).is_none(), "{key}");
        }
        rt.click("right-editor");
        settle(&mut rt);
        assert!(rt.presented("swarm-panel").is_none());
        rt.click("workspace-swarm");
        settle(&mut rt);
        assert!(editor::swarm_visible(&rt.state));
        assert!(rt.presented("swarm-overview").is_some());
        assert!(rt.presented("swarm-work-title").is_some());
        assert!(rt.presented("swarm-goal").is_some());
        assert!(rt.presented("swarm-target-sources").is_none());
        assert!(rt.presented("workspace-preview").is_none());
        assert!(rt.presented("swarm-raw").is_none());
        for key in [
            "swarm-overview",
            "swarm-graph",
            "swarm-posts",
            "swarm-members",
        ] {
            rt.click(key);
            settle(&mut rt);
            assert!(rt.presented(conversation::SCROLL).is_some(), "{key}");
            assert!(rt.presented("inject-send").is_some(), "{key}");
            let elements = rt.elements();
            let visible = elements
                .iter()
                .filter(|e| !e.exiting && e.path.contains("swarm-panel"))
                .flat_map(|e| [e.text.as_deref(), e.label.as_deref()])
                .flatten()
                .collect::<Vec<_>>()
                .join("\n");
            for hidden in [
                "coordinator",
                "verifier",
                "w_investigator_r0_abc",
                "worker_id",
                "debug-model-name",
                "已读至",
                "最近发布",
                "#1",
                "#2",
                "第 1 轮",
            ] {
                assert!(!visible.contains(hidden), "{key} 暴露了 {hidden}");
            }
            assert!(
                visible.contains("协调者") && visible.contains("核验者"),
                "{key} {visible}"
            );
            if key == "swarm-overview" {
                assert!(visible.contains("已完成 0 / 2 项分工"));
                assert!(rt.presented("swarm-approvals").is_none());
            }
            if key == "swarm-graph" {
                assert!(rt.presented("swarm-team-map").is_some());
                assert!(rt.presented("swarm-mentions").is_some());
                rt.click("swarm-zoom-in");
                settle(&mut rt);
                let [x, y, w, h] = rt.presented("swarm-graph-map").unwrap().0;
                let [cx, cy, cw, ch] = rt.presented("swarm-graph-node-2").unwrap().0;
                assert!((cx + cw / 2.0 - x - w / 2.0).abs() < 1.0);
                assert!((cy + ch / 2.0 - y - h / 2.0).abs() < 1.0);
                rt.click("swarm-zoom-fit");
                settle(&mut rt);
                assert!(rt.presented("swarm-graph-map").is_none());
            }
            if key == "swarm-posts" {
                assert!(visible.contains("回复 协调者 · 交叉检查引用 #89"));
            }
            if key == "swarm-members" {
                assert!(visible.contains("sources") && visible.contains("材料复核"));
                assert!(visible.contains("找到需要核对的材料"), "{visible}");
                assert!(rt.presented("swarm-member-search").is_some());
                assert!(rt.presented("swarm-target-verifier").is_none());
            }
            assert!(
                rt.overflow_warnings().is_empty(),
                "{key}: {:?}",
                rt.overflow_warnings()
            );
        }
        rt.click("swarm-member-verifier");
        settle(&mut rt);
        rt.click("swarm-target-verifier");
        settle(&mut rt);
        assert_eq!(
            rt.state.app.works.injections.active.target(),
            Some("verifier")
        );
        assert!(rt.elements().iter().any(|e| {
            e.key
                .as_deref()
                .is_some_and(|key| key.starts_with("inject-message-"))
                && e.label
                    .as_deref()
                    .is_some_and(|name| name.contains("核验者") && !name.contains("verifier"))
        }));
        rt.set_viewport((900.0, 640.0), 1.0);
        settle(&mut rt);
        assert!(rt.presented("swarm-work-title").is_some());
        rt.click("swarm-member-sources");
        settle(&mut rt);
        rt.click("swarm-target-sources");
        settle(&mut rt);
        assert!(rt.state.app.prefs.right_collapsed);
        assert!(rt.presented(conversation::SCROLL).is_some());
        let draft = &rt.state.app.works.injections.active;
        assert_eq!(
            draft
                .request("保留草稿")
                .unwrap()
                .target_worker_id
                .as_deref(),
            Some("sources")
        );
        assert!(rt.presented("swarm-target").is_some());
        rt.update(|r, _| r.app.works.swarm_revision = 9);
        settle(&mut rt);
        assert!(!draft_deliverable(&rt.state));
        assert!(rt.presented("swarm-target-unavailable").is_some());
        rt.update(|r, _| {
            let mut next = board(id);
            next.state.revision = 9;
            next.state.members[0].round = 2;
            edit(r).pending = true;
            edit(r).accept(scope, id, None, 9, Some(next));
        });
        settle(&mut rt);
        assert!(
            !draft_deliverable(&rt.state),
            "同名成员的新一轮执行不能继承未发送的旧纠偏"
        );
        rt.set_viewport((1600.0, 800.0), 1.0);
        rt.update(|r, _| shell::show_panel(r, RightTab::Editor));
        settle(&mut rt);
        rt.click("swarm-target-sources");
        settle(&mut rt);
        assert!(draft_deliverable(&rt.state));
        assert!(editor::swarm_visible(&rt.state));
        rt.update(|r, _| r.app.conn.phase = ConnPhase::Offline);
        settle(&mut rt);
        assert!(rt.presented("swarm-panel").is_some());
        assert!(rt.presented("swarm-target-sources").is_none());
        assert_eq!(rt.state.ui.inject_message.text, "保留草稿");
        assert_eq!(
            rt.state.app.works.injections.active.target(),
            Some("sources")
        );
        assert!(
            rt.overflow_warnings().is_empty(),
            "{:?}",
            rt.overflow_warnings()
        );
        rt.update(|r, _| {
            let mut ordinary = r.app.selected_work().unwrap().clone();
            ordinary.id = "ordinary-task".to_owned();
            ordinary.execution_tier = Tier::Standard;
            r.app.works.selected = Some(ordinary.id.clone());
            r.app.works.detail = Some(ordinary);
        });
        settle(&mut rt);
        assert!(!editor::swarm_visible(&rt.state));
        assert!(current_board(&rt.state).is_none());
        for key in ["workspace-swarm", "swarm-panel", "swarm-member-sources"] {
            assert!(rt.presented(key).is_none(), "{key}");
        }
    });
}
