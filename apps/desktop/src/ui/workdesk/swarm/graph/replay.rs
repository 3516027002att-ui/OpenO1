use openo1_protocol::{SwarmBoard, SwarmPost};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub(super) enum Action {
    Toggle,
    Step(i32),
    Seek(usize),
    Live,
    Speed,
    Pacing,
}

#[derive(Default, Clone, Debug)]
pub(super) struct Player {
    pub cursor: Option<usize>,
    pub playing: bool,
    pub original_gaps: bool,
    speed: usize,
    next: Option<f64>,
    history: Arc<History>,
}

#[derive(Default, Debug, Clone)]
struct History {
    ids: Vec<String>,
    indexed: usize,
    sent: Vec<Vec<u16>>,
    routes: Vec<Vec<u16>>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Edge {
    pub from: usize,
    pub to: usize,
    pub count: u64,
}

#[derive(Default, Debug)]
pub(super) struct Activity {
    pub sent: u64,
    pub received: u64,
    pub posted: bool,
}

#[derive(Debug)]
pub(super) struct Snapshot<'a> {
    pub post: Option<&'a SwarmPost>,
    pub replay: bool,
    pub edges: Vec<Edge>,
    pub activity: Vec<Activity>,
}

// Sequences are contiguous and immutable per Work. Index only message numbers,
// so scrubbing a large board never rereads bodies or duplicates private state.
impl History {
    fn matches(&self, board: &SwarmBoard) -> bool {
        self.indexed <= board.posts.len()
            && self
                .ids
                .iter()
                .eq(board.state.members.iter().map(|m| &m.name))
    }

    fn append(&mut self, board: &SwarmBoard) {
        let n = board.state.members.len();
        let ids = member_index(board);
        if !self.matches(board) {
            self.ids = board.state.members.iter().map(|m| m.name.clone()).collect();
            self.sent = vec![Vec::new(); n];
            self.routes = vec![Vec::new(); n * n];
            self.indexed = 0;
        }
        for post in &board.posts[self.indexed..] {
            let Some(&from) = ids.get(post.sender.as_str()) else {
                continue;
            };
            let seq = post.seq as u16;
            self.sent[from].push(seq);
            for to in &post.recipients {
                if let Some(&to) = ids.get(to.as_str()).filter(|&&to| to != from) {
                    self.routes[from * n + to].push(seq);
                }
            }
        }
        self.indexed = board.posts.len();
    }
}

fn member_index(board: &SwarmBoard) -> HashMap<&str, usize> {
    board
        .state
        .members
        .iter()
        .enumerate()
        .map(|(i, m)| (m.name.as_str(), i))
        .collect()
}

pub(super) fn complete(board: &SwarmBoard) -> bool {
    board.next_before.is_none()
        && board.posts.len() as u64 == board.state.head_seq
        && board.posts.first().is_none_or(|p| p.seq == 1)
}

impl Player {
    pub fn speed(&self) -> f32 {
        [1.0, 2.0, 4.0, 8.0, 0.5][self.speed]
    }

    pub fn pause(&mut self) {
        self.playing = false;
        self.next = None;
    }

    pub fn position(&self, board: &SwarmBoard) -> Option<usize> {
        self.cursor
            .filter(|&at| complete(board) && (1..=board.posts.len()).contains(&at))
    }

    pub fn apply(&mut self, board: &SwarmBoard, action: Action) {
        let total = board.posts.len();
        if !complete(board) || total == 0 {
            self.pause();
            return;
        }
        let at = self.position(board).unwrap_or(total);
        match action {
            Action::Live => {
                self.pause();
                self.cursor = None;
            }
            Action::Seek(i) => {
                self.pause();
                self.cursor = Some(i.clamp(1, total));
            }
            Action::Step(delta) => {
                self.pause();
                self.cursor = Some(at.saturating_add_signed(delta as isize).clamp(1, total));
            }
            Action::Toggle => {
                if self.playing {
                    self.pause();
                } else {
                    self.cursor = Some(if at == total { 1 } else { at });
                    self.playing = total > 1;
                }
            }
            Action::Speed => self.speed = (self.speed + 1) % 5,
            Action::Pacing => self.original_gaps = !self.original_gaps,
        }
        self.next = None;
        self.index(board);
    }

    fn index(&mut self, board: &SwarmBoard) {
        if self.cursor.is_some()
            && (self.history.indexed != board.posts.len() || !self.history.matches(board))
        {
            Arc::make_mut(&mut self.history).append(board);
        }
    }

    fn interval(&self, board: &SwarmBoard, at: usize) -> f64 {
        let delay = if self.original_gaps {
            board.posts[at]
                .ts_ms
                .saturating_sub(board.posts[at - 1].ts_ms)
                .clamp(120, 86_400_000)
        } else {
            1200
        };
        (delay as f64 / (1000.0 * self.speed() as f64)).max(0.08)
    }

    pub fn tick(&mut self, board: &SwarmBoard, now: f64) -> (bool, Option<f64>) {
        let Some(mut at) = self.position(board) else {
            let changed = self.playing;
            self.pause();
            return (changed, None);
        };
        self.index(board);
        if !self.playing {
            return (false, None);
        }
        let due = self.next.is_some_and(|next| next <= now);
        if due && at < board.posts.len() {
            at += 1;
            self.cursor = Some(at);
        }
        if at >= board.posts.len() {
            self.pause();
            return (true, None);
        }
        if due || self.next.is_none() {
            self.next = Some(now + self.interval(board, at));
        }
        (due, self.next)
    }

    pub fn snapshot<'a>(&self, board: &'a SwarmBoard) -> Snapshot<'a> {
        let n = board.state.members.len();
        let mut activity: Vec<_> = (0..n).map(|_| Activity::default()).collect();
        let mut edges = Vec::new();
        let at = self.position(board);
        if let Some(at) = at {
            let mut fallback = History::default();
            let history = if self.history.indexed >= at && self.history.matches(board) {
                &*self.history
            } else {
                fallback.append(board);
                &fallback
            };
            for (index, list) in history.routes.iter().enumerate() {
                let count = list.partition_point(|&seq| seq as usize <= at);
                if count > 0 {
                    edges.push(Edge {
                        from: index / n,
                        to: index % n,
                        count: count as u64,
                    });
                }
            }
            for (item, posts) in activity.iter_mut().zip(&history.sent) {
                item.posted = posts.first().is_some_and(|&seq| seq as usize <= at);
            }
        } else {
            let ids = member_index(board);
            for edge in &board.state.edges {
                if let (Some(&from), Some(&to)) =
                    (ids.get(edge.from.as_str()), ids.get(edge.to.as_str()))
                    && from != to
                    && edge.count > 0
                {
                    edges.push(Edge {
                        from,
                        to,
                        count: edge.count,
                    });
                }
            }
            for (item, member) in activity.iter_mut().zip(&board.state.members) {
                item.posted = member.last_post_seq > 0;
            }
        }
        for e in &edges {
            activity[e.from].sent = activity[e.from].sent.saturating_add(e.count);
            activity[e.to].received = activity[e.to].received.saturating_add(e.count);
        }
        Snapshot {
            post: board.posts[..at.unwrap_or(board.posts.len())].last(),
            replay: at.is_some(),
            edges,
            activity,
        }
    }
}
