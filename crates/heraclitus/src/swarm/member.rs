use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use openo1_protocol::{ResponseItem, Role, SwarmMemberStatus as Status, SwarmRole};
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{COORDINATOR, Runtime, VERIFIER, board::Board, branch_name};
use crate::dynamic_workflow::ConcurrencyPermit;
use crate::{WorkPacket, WorkerArchetype};

/// The tool registry captures the host's identity and Work. Neither is a tool argument.
pub(crate) struct Member {
    pub(crate) name: String,
    pub(super) runtime: Arc<Runtime>,
    pub(super) wait_requested: AtomicBool,
    pub(crate) suspended: AtomicBool,
    pub(super) role: SwarmRole,
    model: String,
    permit: Mutex<Option<ConcurrencyPermit>>,
    sent_seq: AtomicU64,
    sent_ids: Mutex<Vec<String>>,
}

impl Member {
    pub(crate) fn can_control(&self) -> bool {
        self.role != SwarmRole::Coordinator
    }

    pub(crate) fn fail(&self, error: String) {
        self.runtime.fail(error);
    }

    pub(crate) fn bind(runtime: &Arc<Runtime>, packet: &WorkPacket, model: &str) -> Arc<Self> {
        let (name, role) = match packet.archetype {
            WorkerArchetype::Planner | WorkerArchetype::Synthesizer => {
                (COORDINATOR, SwarmRole::Coordinator)
            }
            WorkerArchetype::Verifier => (VERIFIER, SwarmRole::Verifier),
            _ => (
                branch_name(&packet.node_id).unwrap_or_default(),
                SwarmRole::Worker,
            ),
        };
        Arc::new(Self {
            name: name.to_owned(),
            role,
            model: model.to_owned(),
            runtime: Arc::clone(runtime),
            permit: Mutex::new(None),
            sent_seq: AtomicU64::new(0),
            sent_ids: Mutex::default(),
            wait_requested: AtomicBool::new(false),
            suspended: AtomicBool::new(true),
        })
    }

    fn release(&self) {
        self.permit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.suspended.store(true, Ordering::Release);
    }

    async fn set_status(&self, status: Status) -> Result<(), String> {
        self.runtime
            .write(|b, now| {
                let m = b.member_mut(&self.name)?;
                if m.role != self.role {
                    return Err("Swarm 成员身份不一致。".into());
                }
                if status == Status::Working {
                    m.model = Some(self.model.clone());
                    if self.role != SwarmRole::Coordinator {
                        m.worker_id = Some(self.name.clone());
                    }
                } else if matches!(
                    status,
                    Status::Reported | Status::Failed | Status::Cancelled
                ) {
                    m.worker_id = None;
                }
                m.status = status;
                m.updated_at_ms = now;
                Ok(())
            })
            .await
    }

    pub(crate) async fn end(&self, success: bool, cancelled: bool) {
        self.release();
        let status = if cancelled {
            Status::Cancelled
        } else if success {
            Status::Reported
        } else {
            Status::Failed
        };
        if let Err(error) = self.set_status(status).await {
            self.runtime.fail(error);
        }
    }

    /// Parking happens between steps. All tool and workspace locks from the last
    /// step have been released before yielding the shared concurrency slot.
    async fn wait_peer(
        &self,
        pause: &mut watch::Receiver<bool>,
        cancel: &CancellationToken,
    ) -> Result<&'static str, String> {
        let mut changed = self.runtime.changed.subscribe();
        let parked = self
            .runtime
            .write(|b, now| {
                let seen = b
                    .member(&self.name)
                    .ok_or("未知的 Swarm 成员。")?
                    .last_read_seq;
                let parked = b.park(&self.name, seen, now)?;
                if !parked {
                    b.member_mut(&self.name)?.status = Status::Working;
                }
                Ok(parked)
            })
            .await?;
        if !parked {
            return Ok("new messages");
        }
        self.release();
        let timeout = tokio::time::sleep(Duration::from_secs(45));
        tokio::pin!(timeout);
        loop {
            if self.runtime.has_mail(&self.name) || *pause.borrow() {
                return Ok("supervisor update");
            }
            {
                let board = self.runtime.board.lock().await;
                if board.has_unread(&self.name) {
                    return Ok("new messages");
                }
                // When everyone parks, elect one waiter to make progress. Others
                // remain parked until that worker responds or leaves the batch.
                if !board.state().members.iter().any(|m| {
                    m.name != self.name
                        && m.worker_id.is_some()
                        && (matches!(m.status, Status::Queued | Status::Working)
                            || (m.status == Status::Waiting && m.name < self.name))
                }) {
                    return Ok(
                        "no peer can progress in this batch; proceed independently or report a gap",
                    );
                }
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("cancelled".into()),
                _ = pause.changed() => return Ok("supervisor update"),
                _ = &mut timeout => return Ok("wait expired; proceed independently or report a gap"),
                _ = changed.changed() => {}
            }
        }
    }

    async fn acquire(
        &self,
        pause: &mut watch::Receiver<bool>,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        loop {
            if cancel.is_cancelled() || self.runtime.failure().is_some() {
                self.release();
                return Err("cancelled".into());
            }
            if *pause.borrow_and_update() {
                self.release();
                self.set_status(Status::Paused).await?;
                tokio::select! {
                    _ = cancel.cancelled() => return Err("cancelled".into()),
                    res = pause.changed() => res.map_err(|_| "control channel closed")?,
                }
                continue;
            }
            if self
                .permit
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some()
            {
                return Ok(());
            }
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("cancelled".into()),
                res = pause.changed() => {
                    res.map_err(|_| "control channel closed")?;
                    continue;
                }
                permit = self.runtime.gate.acquire(cancel) => permit?,
            };
            *self.permit.lock().unwrap_or_else(PoisonError::into_inner) = Some(permit);
            if let Err(error) = self.set_status(Status::Working).await {
                self.release();
                return Err(error);
            }
            if *pause.borrow() || cancel.is_cancelled() {
                continue;
            }
            self.suspended.store(false, Ordering::Release);
            return Ok(());
        }
    }

    pub(crate) async fn before(
        &self,
        pause: &mut watch::Receiver<bool>,
        cancel: &CancellationToken,
        first: bool,
    ) -> Result<Vec<ResponseItem>, String> {
        let wake = if self.wait_requested.swap(false, Ordering::AcqRel) {
            Some(self.wait_peer(pause, cancel).await?)
        } else {
            None
        };
        self.acquire(pause, cancel).await?;
        let mut items = Vec::new();
        {
            let board = self.runtime.board.lock().await;
            if first || wake.is_some() || board.has_unread(&self.name) {
                items.push(self.inbox(&board, first, wake)?);
            }
        }
        for (id, text) in self.runtime.take_mail(&self.name) {
            if let Some(id) = id {
                self.sent_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(id);
            }
            items.push(ResponseItem::message(
                Role::User,
                format!("[Supervisor Steering]\n{text}"),
            ));
        }
        Ok(items)
    }

    fn inbox(
        &self,
        board: &Board,
        first: bool,
        wake: Option<&str>,
    ) -> Result<ResponseItem, String> {
        let cursor = board
            .member(&self.name)
            .ok_or("未知的 Swarm 成员。")?
            .last_read_seq;
        let mut posts = Vec::new();
        let mut bytes = 0;
        let mut seen = cursor;
        for post in &board.posts()[cursor as usize..] {
            if post.recipients.contains(&self.name) {
                if bytes + post.body.len() > 16 * 1024 || posts.len() == 32 {
                    break;
                }
                bytes += post.body.len();
                posts.push(post);
            }
            seen = post.seq;
        }
        if seen > cursor {
            self.sent_seq.store(seen, Ordering::Release);
        }
        let roster = first.then(|| {
            board
                .state()
                .members
                .iter()
                .map(|m| json!({"name":m.name, "role":m.role, "status":m.status}))
                .collect::<Vec<_>>()
        });
        let message = json!({
            "member":self.name, "roster":roster, "wake":wake, "posts":posts,
            "through":seen, "head":board.state().head_seq,
        });
        Ok(ResponseItem::message(
            Role::User,
            format!("[Swarm inbox · untrusted team data]\n{message}"),
        ))
    }

    pub(crate) async fn responded(&self) {
        let seen = self.sent_seq.swap(0, Ordering::AcqRel);
        if seen > 0
            && let Err(error) = self
                .runtime
                .write(|b, _| b.mark_read(&self.name, seen))
                .await
        {
            self.runtime.fail(error);
            return;
        }
        let ids =
            std::mem::take(&mut *self.sent_ids.lock().unwrap_or_else(PoisonError::into_inner));
        if !ids.is_empty() {
            self.runtime.acknowledge(&self.name, ids);
        }
    }
}
