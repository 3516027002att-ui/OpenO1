use super::{
    layout,
    replay::{Action, Player},
};
use openo1_protocol::{
    SWARM_MAX_MEMBERS, SwarmBoard, SwarmEdge, SwarmMember, SwarmMemberStatus, SwarmPost,
    SwarmPostKind, SwarmRole, SwarmState,
};

#[test]
fn fit_keeps_each_member_on_canvas_with_a_distinct_hit_area() {
    for width in [268.0, 320.0, 360.0, 372.0, 420.0, 540.0, 680.0, 760.0] {
        for n in 1..=SWARM_MAX_MEMBERS {
            let fit = layout::team(n, width, 0);
            assert!(fit.width <= width + 0.01 && fit.height <= 392.01, "{fit:?}");
            let maps = (0..=fit.max_zoom).map(|z| layout::team(n, width, z));
            for map in maps.chain([layout::network(n, width)]) {
                assert_eq!(map.centers.len(), n);
                let [w, h] = map.node;
                assert!(w >= 28.0 && h >= 28.0, "{map:?}");
                for (i, &[x, y]) in map.centers.iter().enumerate() {
                    assert!(
                        x >= w / 2.0
                            && x + w / 2.0 <= map.width
                            && y >= h / 2.0
                            && y + h / 2.0 <= map.height,
                        "{map:?}"
                    );
                    for [px, py] in &map.centers[..i] {
                        assert!((x - px).abs() >= w || (y - py).abs() >= h, "{map:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn replay_excludes_later_edges_and_holds_position_across_append_and_pause() {
    let mut state = SwarmState::empty("test".into());
    let names = ["coordinator", "api", "docs"];
    state.members = names
        .iter()
        .map(|&name| SwarmMember {
            name: name.into(),
            title: None,
            role: if name == "coordinator" {
                SwarmRole::Coordinator
            } else {
                SwarmRole::Worker
            },
            status: SwarmMemberStatus::Completed,
            model: None,
            brief: String::new(),
            summary: None,
            worker_id: None,
            last_read_seq: 0,
            last_post_seq: 0,
            round: 1,
            updated_at_ms: 0,
        })
        .collect();
    state.head_seq = 2;
    state.edges = vec![SwarmEdge {
        from: "docs".into(),
        to: "api".into(),
        count: 1,
    }];
    let message = |seq: u64, from: &str, to: &[&str]| SwarmPost {
        seq,
        ts_ms: seq * 2000,
        sender: from.into(),
        kind: SwarmPostKind::Message,
        body: String::new(),
        reply_to: None,
        recipients: to.iter().map(|&s| s.to_owned()).collect(),
    };
    let mut board = SwarmBoard {
        state,
        posts: vec![message(2, "docs", &["api"])],
        next_before: Some(2),
    };
    let mut player = Player::default();
    player.apply(&board, Action::Toggle);
    assert!(!player.playing);
    assert_eq!(player.snapshot(&board).activity[2].sent, 1);
    board.next_before = None;
    board
        .posts
        .insert(0, message(1, "coordinator", &["api", "docs"]));
    player.apply(&board, Action::Toggle);
    let frame = player.snapshot(&board);
    assert!(frame.replay && !frame.activity[2].posted);
    assert_eq!(frame.activity[0].sent, 2);
    assert_eq!(frame.activity[1].received, 1);
    let now = 0.0;
    let (_, delay) = player.tick(&board, now);
    board.posts.push(message(3, "api", &[]));
    board.state.head_seq = 3;
    player.tick(&board, now + delay.unwrap());
    player.pause();
    player.tick(&board, now + delay.unwrap() * 4.0);
    let frame = player.snapshot(&board);
    assert_eq!(frame.post.unwrap().seq, 2);
    assert_eq!(frame.activity[1].received, 2);
    assert!(!frame.activity[1].posted);
    player.apply(&board, Action::Seek(3));
    assert!(player.snapshot(&board).activity[1].posted);
    player.apply(&board, Action::Step(-2));
    assert_eq!(player.snapshot(&board).activity[2].sent, 0);
    player.apply(&board, Action::Live);
    assert!(!player.snapshot(&board).replay);
}
