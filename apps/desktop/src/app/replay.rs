//! API §2.4. A key may expire or be evicted even after an uncertain write.
//! Acknowledging the old outcome is local. It never dispatches a request.

use std::time::{Duration, Instant};

use crate::api::ApiError;
use crate::api::dto::WorkStatus;
use crate::app::state::{ConnPhase, Connection};

pub const WINDOW: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    selection: u64,
    work: Option<(u64, WorkStatus)>,
}

impl From<u64> for Scope {
    fn from(selection: u64) -> Self {
        Self {
            selection,
            work: None,
        }
    }
}

impl Scope {
    pub fn work(selection: u64, updated_at_ms: u64, status: WorkStatus) -> Self {
        Self {
            selection,
            work: Some((updated_at_ms, status)),
        }
    }
}

/// A rendered acknowledgement belongs to one attempt, selection and connection.
/// Recheck the expiry boundary too, since a new write can repeat an earlier one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    operation: u64,
    daemon: u64,
    scope: Scope,
    stream: u64,
    resync: u64,
    epoch: Option<String>,
    reusable: bool,
}

impl Review {
    pub fn warning(&self) -> &'static str {
        if self.reusable {
            "上次结果未确认，重试仍可能重复执行。"
        } else {
            "上次结果未确认，原键已不可用。再次提交可能重复执行。"
        }
    }
}

#[derive(Clone, Debug)]
pub struct Replay {
    started: Instant,
    daemon: u64,
    stream: u64,
    resync: u64,
    epoch: Option<String>,
    operation: u64,
    checked: Option<Review>,
    original_work: Option<(u64, WorkStatus)>,
}

impl Replay {
    pub fn new(conn: &Connection, operation: u64) -> Self {
        Self {
            started: Instant::now(),
            daemon: conn.daemon_generation,
            stream: conn.stream_generation,
            resync: conn.resync_generation,
            // The last committed cursor can still refer to an older stream.
            // Do not borrow its epoch for a server that omitted its header.
            epoch: conn.stream_epoch.clone(),
            operation,
            checked: None,
            original_work: None,
        }
    }

    pub fn for_work(mut self, scope: Scope) -> Self {
        self.original_work = scope.work;
        self
    }

    fn current(&self, conn: &Connection, scope: Scope) -> Option<Review> {
        if conn.phase != ConnPhase::Ready || conn.resync_pending.is_some() || conn.epoch_changed() {
            return None;
        }
        let same_daemon = match (&self.epoch, &conn.stream_epoch) {
            (Some(a), Some(b)) => !a.is_empty() && a == b,
            (None, None) => {
                self.stream == conn.stream_generation && self.resync == conn.resync_generation
            }
            _ => false,
        };
        Some(Review {
            operation: self.operation,
            daemon: conn.daemon_generation,
            scope,
            stream: conn.stream_generation,
            resync: conn.resync_generation,
            epoch: conn.stream_epoch.clone(),
            reusable: same_daemon
                && self.daemon == conn.daemon_generation
                && self.original_work == scope.work
                && self.started.elapsed() < WINDOW,
        })
    }

    pub fn needed(&self, conn: &Connection, scope: impl Into<Scope>) -> Option<Review> {
        self.current(conn, scope.into())
            .filter(|review| self.checked.as_ref() != Some(review))
    }

    pub fn acknowledge(
        &mut self,
        conn: &Connection,
        scope: impl Into<Scope>,
        shown: &Review,
    ) -> bool {
        if self.needed(conn, scope).as_ref() != Some(shown) {
            return false;
        }
        self.checked = Some(shown.clone());
        true
    }

    /// Call only for the same target and identical request. None blocks the
    /// write. Some(false) requires a new key after explicit local review.
    pub fn approved(&self, conn: &Connection, scope: impl Into<Scope>) -> Option<bool> {
        let review = self.current(conn, scope.into())?;
        (self.checked.as_ref() == Some(&review)).then_some(review.reusable)
    }

    pub fn invalidate_review(&mut self, operation: u64) {
        self.operation = operation;
        self.checked = None;
    }

    pub fn retry(&self, operation: u64) -> Self {
        Self {
            operation,
            checked: None,
            ..self.clone()
        }
    }

    #[cfg(test)]
    pub fn expire(&mut self) {
        self.started -= WINDOW;
    }
}

/// Includes a malformed 2xx receipt, transport loss and HTTP request timeout.
/// Rollback outcomes have their own, stricter rules in work/receipts.rs.
pub fn uncertain(error: &ApiError) -> bool {
    error.is_retryable() || matches!(error, ApiError::Decode(_)) || error.status() == Some(408)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_is_local_single_use_and_expires_with_the_original_window() {
        let mut conn = Connection {
            phase: ConnPhase::Ready,
            stream_epoch: Some("a".into()),
            ..Default::default()
        };
        let mut first = Replay::new(&conn, 1);
        let shown = first.needed(&conn, 7).unwrap();
        assert_eq!(first.approved(&conn, 7), None);
        assert!(!first.acknowledge(&conn, 8, &shown));
        assert!(first.acknowledge(&conn, 7, &shown));
        assert_eq!(first.approved(&conn, 7), Some(true));
        let mut next = first.retry(2);
        assert_eq!(first.started, next.started);
        assert!(!next.acknowledge(&conn, 7, &shown));
        let shown = next.needed(&conn, 7).unwrap();
        conn.stream_generation += 1;
        assert!(!next.acknowledge(&conn, 7, &shown));
        let shown = next.needed(&conn, 7).unwrap();
        assert!(next.acknowledge(&conn, 7, &shown));
        assert_eq!(next.approved(&conn, 7), Some(true));
        next.expire();
        assert_eq!(next.approved(&conn, 7), None);
        assert!(!next.acknowledge(&conn, 7, &shown));
        let expired = next.needed(&conn, 7).unwrap();
        assert!(next.acknowledge(&conn, 7, &expired));
        assert_eq!(next.approved(&conn, 7), Some(false));
    }

    #[test]
    fn replacing_the_endpoint_invalidates_even_a_reused_epoch_and_recent_key() {
        let mut conn = Connection {
            phase: ConnPhase::Ready,
            stream_epoch: Some("same".into()),
            ..Default::default()
        };
        let mut replay = Replay::new(&conn, 1);
        let shown = replay.needed(&conn, 7).unwrap();
        assert!(replay.acknowledge(&conn, 7, &shown));
        conn.daemon_generation += 1;
        assert_eq!(replay.approved(&conn, 7), None);
        assert!(!replay.acknowledge(&conn, 7, &shown));
        let current = replay.needed(&conn, 7).unwrap();
        assert!(replay.acknowledge(&conn, 7, &current));
        assert_eq!(replay.approved(&conn, 7), Some(false));
    }

    #[test]
    fn missing_or_replaced_epoch_cannot_borrow_the_old_cursor_identity() {
        for (old, new, same_stream, reusable) in [
            (None, None, true, true),
            (None, None, false, false),
            (None, Some("a"), false, false),
            (Some("a"), None, false, false),
            (Some("a"), Some("a"), false, true),
            (Some("a"), Some("b"), false, false),
        ] {
            let mut conn = Connection {
                phase: ConnPhase::Ready,
                stream_epoch: old.map(str::to_owned),
                applied_epoch: Some("a".into()),
                ..Default::default()
            };
            let mut replay = Replay::new(&conn, 1);
            if !same_stream {
                conn.stream_generation += 1;
            }
            conn.stream_epoch = new.map(str::to_owned);
            if conn.epoch_changed() {
                assert!(replay.needed(&conn, 7).is_none());
                conn.commit_epoch();
            }
            let shown = replay.needed(&conn, 7).unwrap();
            assert!(replay.acknowledge(&conn, 7, &shown));
            assert_eq!(replay.approved(&conn, 7), Some(reusable));
            conn.resync_pending = Some(0);
            assert_eq!(replay.approved(&conn, 7), None);
        }
    }
}
