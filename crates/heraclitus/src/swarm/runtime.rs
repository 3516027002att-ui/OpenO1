#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use openo1_protocol::{
    SwarmMember, SwarmMemberStatus as Status, SwarmPhase as Phase, SwarmPostKind as Kind,
    SwarmRole as Role, TurnAbortReason,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

use super::{COORDINATOR, SwarmStore, VERIFIER, board::Board, branch_name, compact};
use crate::dynamic_workflow::ConcurrencyGate;
use crate::{
    ContextSnapshot, ProblemMap, SharedState, VerificationVerdict, WorkerReport, now_epoch_ms,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Checkpoint {
    revision: u64,
    head_seq: u64,
    cursors: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_board: Option<Board>,
    pub(crate) histories: BTreeMap<String, ContextSnapshot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    confirmed: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub(crate) followups: usize,
}

#[derive(Default)]
struct Mail {
    workers: BTreeMap<String, u32>,
    pending: BTreeMap<String, Vec<(Option<String>, String)>>,
    admitted: BTreeSet<String>,
    confirmed: BTreeMap<String, BTreeSet<String>>,
    outstanding: BTreeMap<String, u32>,
    delivered: Vec<String>,
}

impl Mail {
    // The scheduler fixes the roster before dispatch. In-flight receipts need one
    // bit per recipient. Checkpoints use names, so a restored plan may reorder them.
    fn bit(&self, name: &str) -> Option<u32> {
        if name == VERIFIER {
            Some(1 << 31)
        } else {
            self.workers.get(name).copied()
        }
    }

    fn distribute(&mut self, target: Option<&str>, id: Option<String>, text: String) {
        if let Some(target) = target {
            let Some(bit) = self.bit(target) else {
                return;
            };
            if let Some(id) = &id {
                self.outstanding.insert(id.clone(), bit);
            }
            self.pending
                .entry(target.into())
                .or_default()
                .push((id, text));
            return;
        }
        let confirmed = id.as_ref().and_then(|id| self.confirmed.get(id));
        let mut remaining = 0;
        for (name, &bit) in &self.workers {
            if confirmed.is_some_and(|set| set.contains(name)) {
                continue;
            }
            self.pending
                .entry(name.clone())
                .or_default()
                .push((id.clone(), text.clone()));
            remaining |= bit;
        }
        if let Some(id) = id
            && remaining != 0
        {
            self.outstanding.insert(id, remaining);
        }
    }

    fn bind(&mut self, map: &ProblemMap) {
        const {
            assert!(openo1_protocol::SWARM_MAX_MEMBERS <= u32::BITS as usize);
        }
        self.workers = map
            .independent_branches
            .iter()
            .enumerate()
            .map(|(i, b)| (b.branch_id.clone(), 1u32 << i))
            .collect();
        for (name, batch) in std::mem::take(&mut self.pending) {
            for (id, text) in batch {
                self.distribute((!name.is_empty()).then_some(name.as_str()), id, text);
            }
        }
    }
}

pub(crate) struct Runtime {
    pub(super) board: Arc<Mutex<Board>>,
    pub(super) gate: Arc<ConcurrencyGate>,
    pub(super) changed: watch::Sender<()>,
    store: Option<Arc<dyn SwarmStore>>,
    failure: OnceLock<String>,
    cancel: CancellationToken,
    mail: StdMutex<Mail>,
}

fn member(name: &str, role: Role, brief: &str, now: u64) -> SwarmMember {
    SwarmMember {
        name: name.into(),
        title: None,
        role,
        brief: compact(brief),
        model: None,
        worker_id: None,
        status: Status::Queued,
        last_read_seq: 0,
        last_post_seq: 0,
        summary: None,
        round: 0,
        updated_at_ms: now,
    }
}

impl Runtime {
    pub(crate) async fn open(
        state: &mut SharedState,
        store: Option<Arc<dyn SwarmStore>>,
        gate: Arc<ConcurrencyGate>,
        cancel: CancellationToken,
    ) -> Result<Arc<Self>, String> {
        if !state.is_swarm() {
            return Err("只有 Swarm 任务可以恢复团队记录。".into());
        }
        let empty = Checkpoint::default();
        let saved = state.swarm.as_deref().unwrap_or(&empty);
        let board = match &store {
            Some(storage) => storage
                .load(&state.run_id)
                .await?
                .map(Board::restore)
                .transpose()?,
            None => saved.local_board.clone(),
        }
        .unwrap_or_else(|| Board::new(state.run_id.clone()));
        if board.state().phase == Phase::Completed {
            return Err("团队已完成交付，请查看原任务的交付结果。".into());
        }
        if (state.swarm.is_none() && board.state().revision != 0)
            || board.state().work_id != state.run_id
            || board.state().revision < saved.revision
            || saved
                .cursors
                .iter()
                .any(|(name, &seq)| seq > saved.head_seq || board.member(name).is_none())
            || saved.confirmed.values().any(|names| {
                names
                    .iter()
                    .any(|name| !board.member(name).is_some_and(|m| m.role == Role::Worker))
            })
            || board.state().head_seq < saved.head_seq
            || (board.state().revision == saved.revision
                && board.state().head_seq != saved.head_seq)
        {
            return Err("Swarm 消息板与任务检查点不一致，已停止恢复。".into());
        }
        let runtime = Arc::new(Self {
            board: Arc::new(Mutex::new(board)),
            gate,
            changed: watch::channel(()).0,
            store,
            cancel,
            failure: OnceLock::new(),
            mail: StdMutex::new(Mail {
                confirmed: saved.confirmed.clone(),
                ..Default::default()
            }),
        });
        runtime
            .write(|b, now| {
                if b.state().members.is_empty() {
                    b.add_member(member(
                        COORDINATOR,
                        Role::Coordinator,
                        "分配任务并综合已核验的交付物",
                        now,
                    ))?;
                    b.add_member(member(
                        VERIFIER,
                        Role::Verifier,
                        "独立检查交付物与执行证据",
                        now,
                    ))?;
                } else {
                    b.validate()?;
                    if b.member(VERIFIER).is_none() {
                        return Err("Swarm 缺失核验者。".into());
                    }
                    let names: Vec<_> = b.state().members.iter().map(|m| m.name.clone()).collect();
                    for name in names {
                        let m = b.member_mut(&name)?;
                        m.worker_id = None;
                        m.updated_at_ms = now;
                        // The board can be newer than the last durable conversation.
                        // Replay from that conversation, never from a speculative turn.
                        m.last_read_seq = saved.cursors.get(&name).copied().unwrap_or_default();
                        if !matches!(m.status, Status::Reported | Status::Completed) {
                            m.status = Status::Queued;
                        }
                    }
                }
                b.set_phase(Phase::Planning, None);
                Ok(())
            })
            .await?;
        state.swarm.get_or_insert_with(Default::default).local_board = None;
        Ok(runtime)
    }

    pub(crate) fn fail(&self, message: String) {
        self.failure.get_or_init(|| message);
        self.cancel.cancel();
    }

    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.get().map(String::as_str)
    }

    /// Keep publication ordered even when a cancelled tool drops its future mid-write.
    pub(super) async fn write<T>(
        self: &Arc<Self>,
        edit: impl FnOnce(&mut Board, u64) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut board = self.board.clone().lock_owned().await;
        if let Some(error) = self.failure() {
            return Err(error.to_owned());
        }
        let before = board.savepoint();
        let first = board.posts().len();
        let now = now_epoch_ms();
        let value = match edit(&mut board, now).and_then(|v| board.commit(now).map(|_| v)) {
            Ok(value) => value,
            Err(error) => {
                board.rollback(before);
                return Err(error);
            }
        };
        if let Some(store) = self.store.clone() {
            let shared = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(error) = store.publish(board.state(), &board.posts()[first..]).await {
                    board.rollback(before);
                    shared.fail(format!("Swarm 写入失败，已停止派发。{error}"));
                    return Err(error);
                }
                shared.changed.send_replace(());
                Ok(())
            })
            .await
            .map_err(|e| {
                self.fail("Swarm 写入任务异常终止。".into());
                e.to_string()
            })??;
        } else {
            self.changed.send_replace(());
        }
        Ok(value)
    }

    /// Called at a scheduler barrier, after the entire dispatch group has drained.
    pub(crate) fn snapshot(&self, state: &mut SharedState) -> Result<Vec<String>, String> {
        let board = self
            .board
            .try_lock()
            .map_err(|_| "Swarm 仍在写入，暂不保存检查点。")?;
        let saved = state.swarm.as_mut().ok_or("Swarm 缺少检查点。")?;
        saved.revision = board.state().revision;
        saved.head_seq = board.state().head_seq;
        saved.cursors = board
            .state()
            .members
            .iter()
            .map(|m| (m.name.clone(), m.last_read_seq))
            .collect();
        if self.store.is_none() {
            saved.local_board = Some(board.clone());
        }
        let mut mail = self
            .mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        saved.confirmed.clone_from(&mail.confirmed);
        Ok(std::mem::take(&mut mail.delivered))
    }

    pub(crate) async fn plan(self: &Arc<Self>, map: &ProblemMap) -> Result<(), String> {
        super::validate_team(map)?;
        self.mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bind(map);
        self.write(|b, now| {
            let has_team = b.state().members.len() > 2;
            if has_team && b.state().members.len() != map.independent_branches.len() + 2 {
                return Err("Swarm 团队与已保存的分工不一致。".into());
            }
            for branch in &map.independent_branches {
                let name = &branch.branch_id;
                if has_team {
                    if b.member(name).is_none_or(|m| {
                        m.role != Role::Worker || m.brief != branch.objective.trim()
                    }) {
                        return Err("Swarm 成员身份与已保存的分工不一致。".into());
                    }
                } else {
                    let mut worker = member(name, Role::Worker, &branch.objective, now);
                    worker.title = branch
                        .title
                        .trim()
                        .lines()
                        .next()
                        .filter(|t| !t.is_empty() && t.len() <= 256)
                        .map(str::to_owned);
                    b.add_member(worker)?;
                }
            }
            if !has_team {
                for branch in &map.independent_branches {
                    b.post_exact(
                        COORDINATOR,
                        Kind::Brief,
                        compact(&branch.objective),
                        std::slice::from_ref(&branch.branch_id),
                        None,
                        now,
                    )?;
                }
            }
            b.member_mut(COORDINATOR)?.status = if b.has_unread(COORDINATOR) {
                Status::Queued
            } else {
                Status::Waiting
            };
            b.set_phase(Phase::Working, None);
            Ok(())
        })
        .await
    }

    pub(crate) async fn dispatch(
        self: &Arc<Self>,
        nodes: &[crate::PlanNode],
        round: usize,
    ) -> Result<(), String> {
        self.write(|b, now| {
            for node in nodes {
                let name = branch_name(&node.node_id).ok_or("无效的 Swarm 分支。")?;
                let m = b.member_mut(name)?;
                if m.role != Role::Worker || m.worker_id.is_some() {
                    return Err("Swarm 不能重复派发活跃成员。".into());
                }
                m.round = m.round.saturating_add(1).max((round + 1) as u32);
                m.worker_id = Some(name.to_owned());
                m.status = Status::Queued;
                m.updated_at_ms = now;
            }
            b.set_phase(
                if round > 0 {
                    Phase::Revising
                } else {
                    Phase::Working
                },
                None,
            );
            Ok(())
        })
        .await
    }

    pub(crate) async fn accept(self: &Arc<Self>, reports: &[WorkerReport]) -> Result<(), String> {
        self.write(|b, now| {
            for report in reports {
                let name = branch_name(&report.node_id).ok_or("无效的 Swarm 执行报告。")?;
                let summary = compact(&report.summary);
                let m = b.member_mut(name)?;
                m.worker_id = None;
                m.summary = Some(summary.clone());
                m.updated_at_ms = now;
                m.status = Status::Reported;
                b.post_exact(
                    name,
                    Kind::Report,
                    summary,
                    &[COORDINATOR.into(), VERIFIER.into()],
                    None,
                    now,
                )?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn verifying(self: &Arc<Self>, round: usize) -> Result<(), String> {
        self.write(|b, now| {
            b.set_phase(Phase::Verifying, None);
            let v = b.member_mut(VERIFIER)?;
            v.round = (round + 1) as u32;
            v.updated_at_ms = now;
            v.status = Status::Working;
            v.model = None;
            Ok(())
        })
        .await
    }

    pub(crate) async fn review(
        self: &Arc<Self>,
        verdict: Option<&VerificationVerdict>,
    ) -> Result<(), String> {
        self.write(|b, now| {
            let ok = verdict.is_some_and(|v| {
                v.passed
                    && !v.stale
                    && v.workspace_remained_clean
                    && v.blocking_issues.is_empty()
                    && v.missing_criteria.is_empty()
            });
            let text = match verdict {
                Some(v) => compact(&format!(
                    "{}{} {} {}",
                    if ok {
                        "核验通过。 "
                    } else {
                        "核验未通过。 "
                    },
                    v.summary,
                    v.blocking_issues.join("，"),
                    v.missing_criteria.join("，")
                )),
                None => "未收到有效的独立核验结果。".to_owned(),
            };
            let v = b.member_mut(VERIFIER)?;
            v.status = if ok {
                Status::Completed
            } else {
                Status::Blocked
            };
            v.worker_id = None;
            v.summary = Some(text.clone());
            v.updated_at_ms = now;
            let targets = if ok {
                [COORDINATOR.into()]
            } else {
                ["all".into()]
            };
            b.post_exact(VERIFIER, Kind::Review, text.clone(), &targets, None, now)?;
            if !ok {
                b.set_phase(Phase::Revising, Some(text));
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn finish(
        self: &Arc<Self>,
        stop: Option<TurnAbortReason>,
        answer: &str,
    ) -> Result<(), String> {
        let (phase, status, text) = match stop {
            None => (Phase::Completed, Status::Completed, compact(answer)),
            Some(TurnAbortReason::Interrupted) => {
                (Phase::Cancelled, Status::Cancelled, "任务已停止。".into())
            }
            Some(TurnAbortReason::BudgetExhausted) => {
                (Phase::Blocked, Status::Blocked, "可用预算已耗尽。".into())
            }
            Some(
                TurnAbortReason::VerificationFailed
                | TurnAbortReason::GoalStalled
                | TurnAbortReason::GoalBlocked,
            ) => (
                Phase::Blocked,
                Status::Blocked,
                "任务未通过验收，请查看核验记录及阻塞原因。".into(),
            ),
            _ => (Phase::Failed, Status::Failed, "团队执行失败。".into()),
        };
        self.write(|b, now| {
            let names: Vec<_> = b.state().members.iter().map(|m| m.name.clone()).collect();
            for name in names {
                let m = b.member_mut(&name)?;
                m.worker_id = None;
                if name == COORDINATOR
                    || !matches!(
                        m.status,
                        Status::Completed | Status::Cancelled | Status::Failed
                    )
                {
                    m.status = status;
                }
                m.updated_at_ms = now;
            }
            let kind = if stop.is_none() {
                Kind::Final
            } else {
                Kind::Blocker
            };
            if b.posts().len() < openo1_protocol::SWARM_MAX_POSTS {
                b.post_exact(COORDINATOR, kind, text.clone(), &[], None, now)?;
            }
            b.set_phase(phase, Some(text));
            Ok(())
        })
        .await
    }

    pub(crate) fn enqueue(&self, target: Option<&str>, id: Option<String>, text: String) {
        if target.is_some_and(|name| !super::board::valid_name(name) || name == COORDINATOR) {
            return;
        }
        let mut mail = self
            .mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if id
            .as_ref()
            .is_some_and(|id| !mail.admitted.insert(id.clone()))
        {
            return;
        }
        if mail.workers.is_empty() {
            mail.pending
                .entry(target.unwrap_or_default().into())
                .or_default()
                .push((id, text));
        } else {
            mail.distribute(target, id, text);
        }
        drop(mail);
        self.changed.send_replace(());
    }

    pub(crate) fn pending(&self) -> BTreeSet<String> {
        self.mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) async fn followups(&self) -> BTreeSet<String> {
        let mut targets = self.pending();
        targets.remove(VERIFIER);
        let board = self.board.lock().await;
        for member in &board.state().members {
            if member.role != Role::Worker || !board.has_unread(&member.name) {
                continue;
            }
            if board.posts()[member.last_read_seq as usize..]
                .iter()
                .any(|p| p.kind == Kind::Question && p.recipients.contains(&member.name))
            {
                targets.insert(member.name.clone());
            }
        }
        targets
    }

    pub(super) fn has_mail(&self, target: &str) -> bool {
        let mail = self
            .mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mail.pending.contains_key(target)
    }

    pub(super) fn take_mail(&self, target: &str) -> Vec<(Option<String>, String)> {
        let mut mail = self
            .mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mail.pending.remove(target).unwrap_or_default()
    }

    pub(super) fn acknowledge(&self, name: &str, ids: Vec<String>) {
        let mut mail = self
            .mail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(bit) = mail.bit(name) else {
            return;
        };
        for id in ids {
            let Some(remaining) = mail.outstanding.get_mut(&id) else {
                continue;
            };
            if *remaining & bit == 0 {
                continue;
            }
            *remaining &= !bit;
            if *remaining == 0 {
                mail.outstanding.remove(&id);
                mail.confirmed.remove(&id);
                mail.delivered.push(id);
            } else {
                mail.confirmed.entry(id).or_default().insert(name.into());
            }
        }
    }
}
