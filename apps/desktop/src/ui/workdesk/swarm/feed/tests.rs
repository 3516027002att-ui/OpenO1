use super::*;
use openo1_protocol::{SwarmMember, SwarmMemberStatus, SwarmPostKind, SwarmRole, SwarmState};

#[cfg(debug_assertions)]
#[test]
fn narrow_feed_clamps_rendered_markdown_and_preserves_recipient_and_filter_actions() {
    use super::super::Tier;
    use crate::app::Screen;
    use crate::ui::workdesk::layout_tests::{headless, settle, work_root};
    use rune::{Env, Runtime};

    headless(|| {
        let mut root = work_root(Screen::Work);
        let mut work = root.app.works.list[0].clone();
        work.execution_tier = Tier::Swarm;
        root.app.works.selected = Some(work.id.clone());
        root.app.works.detail = Some(work.clone());
        let scope = Scope::current(&root);
        let ui = edit(&mut root);
        ui.bind(scope, &work.id);
        ui.tab = Tab::Posts;
        update(ui, 1, 2);
        let board = Arc::make_mut(ui.board.as_mut().unwrap());
        board.state.work_id = work.id;
        board.posts[1].body = "**核实** 依据已附在说明中，请对照下一步的边界条件。".repeat(16);
        board.posts[1].recipients = vec!["coordinator".into()];
        board.posts[1].reply_to = Some(1);
        let mut rt = Runtime::new(
            root,
            |root, cx| {
                let width = cx.window_width() - 28.0;
                col().w_full().h_full().px(14.0).child(view(
                    root,
                    current_board(root).unwrap(),
                    width,
                ))
            },
            (400.0, 760.0),
            Env::new(false, 1.0),
        );
        settle(&mut rt);
        assert!(rt.presented("swarm-expand-1").is_none());
        assert!(rt.presented("swarm-time-2").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("@协调者"))
        );
        let excerpt = |rt: &Runtime<Root>| rt.presented("swarm-excerpt-2").unwrap().0[3];
        assert!((excerpt(&rt) - 100.0).abs() < 1.0);
        rt.click("swarm-expand-2");
        settle(&mut rt);
        assert!(excerpt(&rt) > 100.0);
        rt.click("swarm-feed-filters");
        settle(&mut rt);
        rt.click("swarm-feed-from");
        settle(&mut rt);
        rt.click("swarm-feed-from-2");
        settle(&mut rt);
        assert_eq!(get(&rt.state).feed.index.visible, [2]);
        rt.click("swarm-reply-2");
        settle(&mut rt);
        assert_eq!(get(&rt.state).feed.focus, Some(1));
        assert!(rt.presented("swarm-message-1").is_some());
        assert!(
            rt.overflow_warnings().is_empty(),
            "{:?}",
            rt.overflow_warnings()
        );
    });
}

fn update(ui: &mut SwarmUi, first: u64, last: u64) {
    let mut state = SwarmState::empty("test".into());
    state.head_seq = last;
    for name in ["coordinator", "w_reader", "docs"] {
        state.members.push(SwarmMember {
            name: name.into(),
            title: (name == "w_reader").then(|| "材料复核".into()),
            role: if name == "coordinator" {
                SwarmRole::Coordinator
            } else {
                SwarmRole::Worker
            },
            brief: String::new(),
            status: SwarmMemberStatus::Working,
            model: None,
            worker_id: None,
            last_read_seq: 0,
            last_post_seq: 0,
            summary: None,
            round: 1,
            updated_at_ms: 0,
        });
    }
    let posts = (first..=last)
        .map(|seq| SwarmPost {
            seq,
            ts_ms: seq,
            sender: if seq % 2 == 0 {
                "w_reader".into()
            } else {
                "docs".into()
            },
            recipients: if seq % 3 == 0 {
                vec!["coordinator".into()]
            } else {
                Vec::new()
            },
            kind: SwarmPostKind::Message,
            body: format!("Example {seq}"),
            reply_to: None,
        })
        .collect();
    ui.board = Some(Arc::new(SwarmBoard {
        state,
        posts,
        next_before: (first > 1).then_some(first),
    }));
    ingest(ui);
}

#[test]
fn search_and_quoted_reports_use_the_readable_body_without_rewriting_user_examples() {
    let mut ui = SwarmUi::default();
    update(&mut ui, 1, 4);
    let board = Arc::make_mut(ui.board.as_mut().unwrap());
    let posts = &mut board.posts;
    posts[0].kind = SwarmPostKind::Report;
    posts[0].body = r#"{"summary":"材料齐全","worker_id":"internal_42"}"#.into();
    posts[1].kind = SwarmPostKind::Review;
    posts[1].body = r#"{"metadata":{"node_id":"internal_43"}}"#.into();
    posts[2].body = r#"{"worker_id":"示例一"}"#.into();
    posts[3].kind = SwarmPostKind::Report;
    posts[3].body = "```json\n{\"branch_id\":\"示例二\"}\n```".into();
    assert_eq!(post::visible_text(&posts[0]), "材料齐全");
    assert_eq!(post::visible_text(&posts[1]), "核验");
    for p in &posts[2..] {
        assert_eq!(post::visible_text(p), p.body);
    }
    assert_eq!(
        super::super::member_note("实测 **37 ℃**，见 `alpha_v2.txt`。").as_deref(),
        Some("实测 37 ℃，见 alpha_v2.txt。")
    );
    assert_eq!(
        super::super::plain_excerpt(post::visible_text(&posts[3])),
        r#"{"branch_id":"示例二"}"#
    );
    ui.feed.filters.search = TextEdit::new("internal_");
    ui.feed.index.sync(board, &ui.feed.filters, true);
    assert!(ui.feed.index.visible.is_empty());
    ui.feed.filters.search = TextEdit::new("材料齐全");
    ui.feed.index.sync(board, &ui.feed.filters, true);
    assert_eq!(ui.feed.index.visible, [1]);
}

#[test]
fn search_extends_both_ends_without_double_counting_and_matches_the_displayed_name() {
    let mut ui = SwarmUi {
        tab: Tab::Posts,
        ..Default::default()
    };
    ui.feed.filters.search = TextEdit::new("材料复核");
    ui.feed.filters.to = Recipient::Member("coordinator".into());
    update(&mut ui, 7, 12);
    assert!(wants_history(&ui));
    update(&mut ui, 1, 18);
    update(&mut ui, 1, 18);
    assert!(!wants_history(&ui));
    assert_eq!(ui.feed.index.visible, [6, 12, 18]);
    assert_eq!(ui.feed.index.counts["w_reader"], 9);
    ui.feed.filters.hidden.insert("w_reader".into());
    let board = ui.board.as_deref().unwrap();
    ui.feed.index.sync(board, &ui.feed.filters, true);
    assert!(ui.feed.index.visible.is_empty());
}

#[test]
fn detached_reader_keeps_the_page_while_a_reference_loads_across_history() {
    let mut ui = SwarmUi {
        tab: Tab::Posts,
        ..Default::default()
    };
    update(&mut ui, 401, 600);
    ui.feed.detached = true;
    update(&mut ui, 401, 603);
    assert_eq!(ui.feed.unread_after, Some(600));
    assert_eq!(
        ui.feed.index.visible[ui.feed.window()],
        (401..=600).collect::<Vec<_>>()
    );
    ui.feed.seek = Some(Seek::Reveal(42));
    update(&mut ui, 201, 603);
    assert!(wants_history(&ui));
    assert_eq!(ui.feed.jump, None);
    update(&mut ui, 1, 603);
    assert_eq!(ui.feed.jump, Some(42));
    assert!(ui.feed.index.visible[ui.feed.window()].contains(&42));
    assert!(!wants_history(&ui));
    ui.feed.latest();
    assert_eq!(ui.feed.window(), 403..603);
    assert_eq!(ui.feed.unread_after, None);
    assert!(
        ui.board
            .as_deref()
            .unwrap()
            .state
            .members
            .iter()
            .all(|m| m.last_read_seq == 0)
    );
}
