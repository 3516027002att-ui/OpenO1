use std::collections::BTreeMap;
use std::sync::Arc;

use openo1_protocol::{
    SWARM_MAX_MEMBERS, SWARM_MAX_POST_BYTES, SWARM_MAX_POSTS, SwarmBoard, SwarmEdge, SwarmMember,
    SwarmMemberStatus as Status, SwarmPhase, SwarmPost, SwarmPostKind, SwarmState,
};
use serde::{Deserialize, Serialize, Serializer};

const READ_LIMIT: usize = 200;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Index {
    names: BTreeMap<String, usize>,
    edge_slots: BTreeMap<(usize, usize), usize>,
    last_in: [u64; SWARM_MAX_MEMBERS],
    last_out: [u64; SWARM_MAX_MEMBERS],
}

/// Only the Work scheduler mutates the board. History positions are stable for
/// the lifetime of the Work. A cloned checkpoint shares the immutable prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SwarmBoard")]
pub(crate) struct Board {
    state: SwarmState,
    #[serde(serialize_with = "serialize_posts")]
    posts: Arc<Vec<SwarmPost>>,
    #[serde(skip)]
    index: Index,
}

/// A private undo point for exactly one unpublished write by the scheduler.
/// The log itself is append-only, so rolling back needs only its old length.
#[derive(Debug)]
pub(crate) struct BoardSavepoint {
    state: SwarmState,
    index: Index,
}

fn serialize_posts<S: Serializer>(posts: &[SwarmPost], serializer: S) -> Result<S::Ok, S::Error> {
    posts.serialize(serializer)
}

impl TryFrom<SwarmBoard> for Board {
    type Error = String;

    fn try_from(board: SwarmBoard) -> Result<Self, String> {
        Self::restore(board)
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    SwarmMember::valid_name(name)
}

fn name_byte(c: u8) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-')
}

fn check_post(seq: u64, body: &str, reply_to: Option<u64>) -> Result<(), String> {
    if body.len() > SWARM_MAX_POST_BYTES || body.trim().is_empty() {
        return Err("Swarm posts require non-empty text within the byte limit".into());
    }
    if reply_to.is_some_and(|id| id == 0 || id >= seq) {
        return Err("Swarm reply must refer to an earlier board post".into());
    }
    Ok(())
}

impl Index {
    fn lookup(&self, name: &str) -> Result<usize, String> {
        self.names
            .get(name)
            .copied()
            .ok_or_else(|| format!("unknown Swarm member: {name}"))
    }

    fn check_state(&self, state: &SwarmState) -> Result<(), String> {
        if state.work_id.trim().is_empty()
            || state.revision > i64::MAX as u64
            || state
                .summary
                .as_deref()
                .is_some_and(|s| s.len() > SWARM_MAX_POST_BYTES)
            || (state.members.len() != self.names.len())
            || (!state.members.is_empty() && !self.names.contains_key("coordinator"))
        {
            return Err("invalid Swarm work, revision, summary or roster".into());
        }
        for (i, member) in state.members.iter().enumerate() {
            member.validate_at(state.head_seq)?;
            if self.names.get(&member.name) != Some(&i)
                || self.last_out[i] != member.last_post_seq
                || (member.status == Status::Waiting && self.last_in[i] > member.last_read_seq)
            {
                return Err("inconsistent Swarm member, post cursor or pending wakeup".into());
            }
        }
        Ok(())
    }

    fn rebuild(state: &SwarmState, posts: &[SwarmPost]) -> Result<Self, String> {
        if state.members.len() > SWARM_MAX_MEMBERS
            || state.edges.len() > SWARM_MAX_MEMBERS * (SWARM_MAX_MEMBERS - 1)
            || state.head_seq != posts.len() as u64
            || posts.len() > SWARM_MAX_POSTS
        {
            return Err("incomplete or oversized Swarm board".into());
        }
        let mut index = Self::default();
        for (i, member) in state.members.iter().enumerate() {
            if index.names.insert(member.name.clone(), i).is_some() {
                return Err("duplicate Swarm member".into());
            }
        }
        for (i, edge) in state.edges.iter().enumerate() {
            let pair = (index.lookup(&edge.from)?, index.lookup(&edge.to)?);
            if pair.0 == pair.1 || edge.count == 0 || index.edge_slots.insert(pair, i).is_some() {
                return Err("invalid or duplicate Swarm edge".into());
            }
        }
        let mut counts = vec![0u64; state.edges.len()];
        for (i, post) in posts.iter().enumerate() {
            if post.seq != i as u64 + 1 || post.recipients.len() > SWARM_MAX_MEMBERS {
                return Err("invalid Swarm sequence or recipient count".into());
            }
            check_post(post.seq, &post.body, post.reply_to)?;
            let sender = index.lookup(&post.sender)?;
            index.last_out[sender] = post.seq;
            for name in &post.recipients {
                let target = index.lookup(name)?;
                if target == sender || index.last_in[target] == post.seq {
                    return Err("invalid or duplicate Swarm recipient".into());
                }
                index.last_in[target] = post.seq;
                let slot = index
                    .edge_slots
                    .get(&(sender, target))
                    .ok_or("missing Swarm edge")?;
                counts[*slot] += 1;
            }
        }
        if state
            .edges
            .iter()
            .zip(counts)
            .any(|(edge, n)| edge.count != n)
        {
            return Err("Swarm edge weights do not match the board".into());
        }
        index.check_state(state)?;
        Ok(index)
    }
}

impl Board {
    pub(crate) fn new(work_id: String) -> Self {
        Self {
            state: SwarmState::empty(work_id),
            posts: Arc::default(),
            index: Index::default(),
        }
    }

    pub(crate) fn restore(board: SwarmBoard) -> Result<Self, String> {
        if board.next_before.is_some() {
            return Err("cannot restore a partial Swarm page".into());
        }
        let index = Index::rebuild(&board.state, &board.posts)?;
        Ok(Self {
            state: board.state,
            posts: Arc::new(board.posts),
            index,
        })
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if Index::rebuild(&self.state, &self.posts)? != self.index {
            return Err("inconsistent Swarm board index".into());
        }
        Ok(())
    }

    pub(crate) fn state(&self) -> &SwarmState {
        &self.state
    }

    pub(crate) fn posts(&self) -> &[SwarmPost] {
        &self.posts
    }

    pub(crate) fn savepoint(&self) -> BoardSavepoint {
        BoardSavepoint {
            state: self.state.clone(),
            index: self.index.clone(),
        }
    }

    pub(crate) fn rollback(&mut self, checkpoint: BoardSavepoint) {
        assert_eq!(checkpoint.state.work_id, self.state.work_id);
        let head = checkpoint.state.head_seq as usize;
        assert!(head <= self.posts.len());
        if head != self.posts.len() {
            Arc::make_mut(&mut self.posts).truncate(head);
        }
        self.state = checkpoint.state;
        self.index = checkpoint.index;
    }

    pub(crate) fn member(&self, name: &str) -> Option<&SwarmMember> {
        self.state.members.get(*self.index.names.get(name)?)
    }

    pub(crate) fn member_mut(&mut self, name: &str) -> Result<&mut SwarmMember, String> {
        Ok(&mut self.state.members[self.index.lookup(name)?])
    }

    pub(crate) fn add_member(&mut self, member: SwarmMember) -> Result<(), String> {
        member.validate_at(self.state.head_seq)?;
        let slot = self.state.members.len();
        if slot >= SWARM_MAX_MEMBERS {
            return Err("Swarm roster is full".into());
        }
        if member.last_post_seq != 0 || self.index.names.contains_key(&member.name) {
            return Err("Swarm member already exists or has prior posts".into());
        }
        self.index.names.insert(member.name.clone(), slot);
        self.state.members.push(member);
        Ok(())
    }

    pub(crate) fn set_phase(&mut self, phase: SwarmPhase, summary: Option<String>) {
        self.state.phase = phase;
        self.state.summary = summary;
    }

    pub(crate) fn commit(&mut self, now: u64) -> Result<(), String> {
        self.index.check_state(&self.state)?;
        if self.state.revision == i64::MAX as u64 {
            return Err("Swarm board revision exhausted".into());
        }
        self.state.revision += 1;
        self.state.updated_at_ms = now;
        Ok(())
    }

    pub(crate) fn read_since(&self, since: u64, limit: usize) -> Result<&[SwarmPost], String> {
        if since > self.state.head_seq || limit == 0 {
            return Err("invalid Swarm board cursor or read limit".into());
        }
        let start = since as usize;
        Ok(&self.posts[start..(start + limit.min(READ_LIMIT)).min(self.posts.len())])
    }

    pub(crate) fn has_unread(&self, name: &str) -> bool {
        self.index
            .names
            .get(name)
            .is_some_and(|&i| self.index.last_in[i] > self.state.members[i].last_read_seq)
    }

    /// The scheduler supplies the highest sequence actually delivered to this
    /// member. Never substitute the latest global head when acknowledging a turn.
    pub(crate) fn mark_read(&mut self, name: &str, seen: u64) -> Result<(), String> {
        let head = self.state.head_seq;
        let member = self.member_mut(name)?;
        if seen < member.last_read_seq || seen > head {
            return Err("stale or future Swarm read cursor".into());
        }
        member.last_read_seq = seen;
        Ok(())
    }

    pub(crate) fn park(&mut self, name: &str, seen: u64, now: u64) -> Result<bool, String> {
        let i = self.index.lookup(name)?;
        if !matches!(
            self.state.members[i].status,
            Status::Working | Status::Waiting | Status::Queued | Status::Reported
        ) {
            return Err("Swarm member cannot enter a wait from this status".into());
        }
        self.mark_read(name, seen)?;
        let parked = self.index.last_in[i] <= seen;
        let member = &mut self.state.members[i];
        member.status = if parked {
            Status::Waiting
        } else {
            Status::Queued
        };
        member.updated_at_ms = now;
        Ok(parked)
    }

    pub(crate) fn post(
        &mut self,
        sender: &str,
        kind: SwarmPostKind,
        body: String,
        recipients: &[String],
        reply_to: Option<u64>,
        now: u64,
    ) -> Result<u64, String> {
        if !recipients.is_empty() {
            return self.post_exact(sender, kind, body, recipients, reply_to, now);
        }
        check_post(self.state.head_seq + 1, &body, reply_to)?;
        let mut targets = [false; SWARM_MAX_MEMBERS];
        for mention in mentions(&body) {
            if mention == "all" {
                targets.fill(true);
                break;
            }
            if let Some(&i) = self.index.names.get(mention) {
                targets[i] = true;
            }
        }
        self.append(sender, kind, body, targets, reply_to, now)
    }

    pub(crate) fn post_exact(
        &mut self,
        sender: &str,
        kind: SwarmPostKind,
        body: String,
        recipients: &[String],
        reply_to: Option<u64>,
        now: u64,
    ) -> Result<u64, String> {
        check_post(self.state.head_seq + 1, &body, reply_to)?;
        if recipients.len() > SWARM_MAX_MEMBERS {
            return Err("too many Swarm recipients".into());
        }
        let mut targets = [false; SWARM_MAX_MEMBERS];
        for recipient in recipients {
            let name = recipient.strip_prefix('@').unwrap_or(recipient);
            if name == "all" {
                targets.fill(true);
            } else {
                targets[self.index.lookup(name)?] = true;
            }
        }
        self.append(sender, kind, body, targets, reply_to, now)
    }

    fn append(
        &mut self,
        sender: &str,
        kind: SwarmPostKind,
        body: String,
        targets: [bool; SWARM_MAX_MEMBERS],
        reply_to: Option<u64>,
        now: u64,
    ) -> Result<u64, String> {
        let from = self.index.lookup(sender)?;
        if self.posts.len() >= SWARM_MAX_POSTS {
            return Err("Swarm board is full".into());
        }
        let seq = self.state.head_seq + 1;
        let mut recipients = Vec::new();
        for (i, member) in self.state.members.iter_mut().enumerate() {
            if i == from {
                self.index.last_out[i] = seq;
                member.last_post_seq = seq;
                member.updated_at_ms = now;
            } else if targets[i] {
                let to = member.name.clone();
                self.index.last_in[i] = seq;
                if member.status == Status::Waiting {
                    member.status = Status::Queued;
                    member.updated_at_ms = now;
                }
                let slot = *self.index.edge_slots.entry((from, i)).or_insert_with(|| {
                    self.state.edges.push(SwarmEdge {
                        from: sender.to_owned(),
                        to: to.clone(),
                        count: 0,
                    });
                    self.state.edges.len() - 1
                });
                self.state.edges[slot].count += 1;
                recipients.push(to);
            }
        }
        Arc::make_mut(&mut self.posts).push(SwarmPost {
            seq,
            ts_ms: now,
            sender: sender.to_owned(),
            recipients,
            kind,
            body,
            reply_to,
        });
        self.state.head_seq = seq;
        Ok(seq)
    }
}

fn mentions(body: &str) -> impl Iterator<Item = &str> {
    let mut code = false;
    body.char_indices().filter_map(move |(offset, ch)| {
        if ch == '`' {
            code = !code;
        }
        if code || ch != '@' {
            return None;
        }
        if body[..offset]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii() && !c.is_whitespace() && !"(,;:![{".contains(c))
        {
            return None;
        }
        let suffix = &body[offset + 1..];
        let len = suffix.bytes().take_while(|&c| name_byte(c)).count();
        let (name, rest) = suffix.split_at(len);
        if rest.starts_with(['@', '/', '\\'])
            || rest.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
            || rest
                .strip_prefix('.')
                .and_then(|x| x.as_bytes().first())
                .is_some_and(u8::is_ascii_alphanumeric)
        {
            return None;
        }
        (name == "all" || valid_name(name)).then_some(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use SwarmPostKind::Message;
    use openo1_protocol::SwarmRole;

    fn roster() -> Board {
        let mut board = Board::new("work-1".into());
        for (name, role) in [
            ("coordinator", SwarmRole::Coordinator),
            ("api", SwarmRole::Worker),
            ("ui", SwarmRole::Worker),
            ("verifier", SwarmRole::Verifier),
        ] {
            board
                .add_member(SwarmMember {
                    name: name.into(),
                    title: None,
                    role,
                    brief: "implement / verify".into(),
                    status: Status::Working,
                    model: None,
                    worker_id: (role != SwarmRole::Coordinator).then(|| name.to_owned()),
                    last_read_seq: 0,
                    last_post_seq: 0,
                    summary: None,
                    round: 1,
                    updated_at_ms: 1,
                })
                .unwrap();
        }
        board
    }

    #[test]
    fn directed_delivery_cannot_be_lost_between_read_and_park() {
        let mut board = roster();
        board
            .post("coordinator", Message, "@ui 看一下".into(), &[], None, 2)
            .unwrap();
        let seen = board.read_since(0, 1).unwrap()[0].seq;
        board
            .post("api", Message, "@ui 接口已就绪".into(), &[], Some(seen), 3)
            .unwrap();
        assert!(!board.park("ui", seen, 4).unwrap());
        assert!(board.has_unread("ui"));
        let ui = board.member("ui").unwrap();
        assert_eq!((ui.status, ui.last_read_seq), (Status::Queued, 1));
        let seen = board.read_since(seen, 1).unwrap()[0].seq;
        board
            .post("api", Message, "@verifier 交给你了".into(), &[], None, 5)
            .unwrap();
        assert!(board.park("ui", seen, 6).unwrap());
        assert!(!board.has_unread("ui"));
        let snapshot = board.clone();
        assert!(board.park("ui", 1, 7).is_err());
        assert!(board.park("ui", 4, 7).is_err());
        assert_eq!(board, snapshot);
        board
            .post("api", Message, "请 @ui 复测".into(), &[], Some(2), 8)
            .unwrap();
        assert_eq!(board.member("ui").unwrap().status, Status::Queued);
        assert_eq!(snapshot.member("ui").unwrap().status, Status::Waiting);
        assert_eq!(snapshot.posts().len(), 3);
    }

    #[test]
    fn only_explicit_valid_targets_or_standalone_mentions_wake_once() {
        let mut board = roster();
        board.park("ui", 0, 1).unwrap();
        board.park("api", 0, 1).unwrap();
        board.member_mut("coordinator").unwrap().status = Status::Paused;
        board.member_mut("verifier").unwrap().status = Status::Completed;
        let noise = "foo@ui team@api.org /@ui @uiCore @ui-docs @@ui `@all` @api.ts";
        board
            .post("api", Message, noise.into(), &[], None, 2)
            .unwrap();
        board
            .post_exact("api", Message, "引用 @all".into(), &[], None, 2)
            .unwrap();
        board
            .post("api", Message, "@all".into(), &["verifier".into()], None, 3)
            .unwrap();
        assert_eq!(board.member("ui").unwrap().status, Status::Waiting);
        let before = board.clone();
        for invalid in [vec!["ui".into(), "missing".into()], vec!["@bad".into()]] {
            assert!(
                board
                    .post("api", Message, "unroutable".into(), &invalid, None, 4)
                    .is_err()
            );
        }
        assert!(
            board
                .post("typo", Message, "from api".into(), &[], None, 4)
                .is_err()
        );
        assert!(
            board
                .post("api", Message, "@ui".into(), &[], Some(4), 4)
                .is_err()
        );
        assert_eq!(before, board);
        board
            .post("api", Message, "请@ui，@ui！@api".into(), &[], None, 4)
            .unwrap();
        assert_eq!(board.posts()[3].recipients, ["ui"]);
        board
            .post("api", Message, "@ui @all @ui".into(), &[], Some(1), 5)
            .unwrap();
        let member = |name| board.member(name).unwrap().status;
        assert_eq!(member("api"), Status::Waiting);
        assert_eq!(member("ui"), Status::Queued);
        assert_eq!(member("verifier"), Status::Completed);
        assert_eq!(member("coordinator"), Status::Paused);
        assert_eq!(
            board
                .state()
                .edges
                .iter()
                .find(|e| e.to == "ui")
                .unwrap()
                .count,
            2
        );
        board.validate().unwrap();
    }

    #[test]
    fn paging_preserves_pending_delivery_and_overflow_cannot_wake_a_member() {
        let mut board = roster();
        for seq in 1..=SWARM_MAX_POSTS {
            let body = if seq == READ_LIMIT + 1 { "@ui" } else { "log" };
            board
                .post("api", Message, body.into(), &[], None, seq as u64)
                .unwrap();
        }
        let page = board.read_since(0, usize::MAX).unwrap();
        let seen = page.last().unwrap().seq;
        assert_eq!(seen, READ_LIMIT as u64);
        assert!(!board.park("ui", seen, 5000).unwrap());
        let delivery = board.read_since(seen, 1).unwrap().first().unwrap();
        assert_eq!(delivery.recipients, ["ui"]);
        assert!(board.park("ui", delivery.seq, 5001).unwrap());
        let before = board.clone();
        assert!(
            board
                .post("api", Message, "@ui overflow".into(), &[], None, 5002)
                .is_err()
        );
        assert_eq!(board, before);
        board.validate().unwrap();
    }

    #[test]
    fn restoring_a_board_validates_history_and_reconstructs_wakeups() {
        let mut board = roster();
        board
            .post("api", Message, "@ui 数据已就绪".into(), &[], None, 1)
            .unwrap();
        board
            .post("ui", Message, "@api".into(), &[], Some(1), 2)
            .unwrap();
        board.set_phase(SwarmPhase::Working, None);
        board.commit(3).unwrap();
        let encoded = serde_json::to_value(&board).unwrap();
        let mut restored = serde_json::from_value::<Board>(encoded.clone()).unwrap();
        assert_eq!(restored, board);
        assert!(!restored.park("api", 1, 4).unwrap());
        for (field, bad) in [
            ("/posts/1/seq", serde_json::json!(3)),
            ("/posts/1/reply_to", serde_json::json!(2)),
            ("/posts/0/sender", serde_json::json!("former")),
            ("/posts/0/recipients", serde_json::json!(["ui", "ui"])),
            ("/state/members/1/last_post_seq", serde_json::json!(2)),
            ("/state/members/1/last_read_seq", serde_json::json!(3)),
            ("/state/members/1/status", serde_json::json!("waiting")),
            ("/state/members/2/name", serde_json::json!("api")),
            ("/state/edges/0/count", serde_json::json!(2)),
        ] {
            let mut corrupt = encoded.clone();
            *corrupt.pointer_mut(field).unwrap() = bad;
            assert!(serde_json::from_value::<Board>(corrupt).is_err(), "{field}");
        }
    }

    #[test]
    fn failed_publish_rewinds_the_entire_batch_without_copying_the_log() {
        let mut board = roster();
        board
            .post("api", Message, "@ui first".into(), &[], None, 1)
            .unwrap();
        assert!(board.park("ui", 1, 1).unwrap());
        board.commit(1).unwrap();
        let point = board.savepoint();
        let first_body = board.posts()[0].body.as_ptr();
        board
            .post("api", Message, "@ui retry".into(), &[], Some(1), 2)
            .unwrap();
        board
            .post("api", Message, "@verifier review".into(), &[], None, 2)
            .unwrap();
        board.commit(2).unwrap();
        assert_eq!(board.member("ui").unwrap().status, Status::Queued);
        board.rollback(point);
        assert_eq!(board.posts()[0].body.as_ptr(), first_body);
        assert_eq!(board.posts().len(), 1);
        assert_eq!(board.state().revision, 1);
        assert!(!board.has_unread("ui"));
        assert!(!board.has_unread("verifier"));
        assert_eq!(board.member("ui").unwrap().status, Status::Waiting);
        board.validate().unwrap();
        assert_eq!(
            board
                .post("ui", Message, "@api reply".into(), &[], Some(1), 3)
                .unwrap(),
            2
        );
        board.commit(3).unwrap();
        board.validate().unwrap();
    }
}
