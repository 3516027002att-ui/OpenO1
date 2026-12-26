use std::path::PathBuf;
use std::sync::Arc;

use openo1_protocol::ApprovalPolicy;
use openo1_protocol::Event;
use openo1_protocol::Op;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::Submission;
use openo1_protocol::TruncationPolicy;
use openo1_tools::ToolRegistry;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::model::ModelClient;
use crate::submission_loop::run_submission_loop;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session submission channel closed")]
    ChannelClosed,
    #[error("session background task join error: {0}")]
    Join(String),
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub model: String,
    pub instructions: String,
    pub approval_policy: ApprovalPolicy,
    pub sandbox_policy: SandboxPolicy,
    pub truncation_policy: TruncationPolicy,
    pub max_turns: Option<usize>,
    pub max_history_tokens: usize,
}

impl SessionConfig {
    pub fn new(cwd: PathBuf, model: impl Into<String>) -> Self {
        let workspace_root = cwd.clone();
        Self {
            cwd,
            workspace_root,
            model: model.into(),
            instructions: DEFAULT_INSTRUCTIONS.to_string(),
            approval_policy: ApprovalPolicy::default(),
            sandbox_policy: SandboxPolicy::default(),
            truncation_policy: TruncationPolicy::default(),
            max_turns: None,
            max_history_tokens: 120_000,
        }
    }
}

pub const DEFAULT_INSTRUCTIONS: &str = "\
You are a precise coding and reasoning agent operating inside a workspace.
Use the tools available for this task to inspect files, make targeted edits, and verify changes before claiming completion. When a result is partial, follow its continuation instructions before drawing conclusions. Never repeat an operation with side effects just to recover output.";

pub struct Session;

pub struct SessionHandle {
    sub_tx: mpsc::UnboundedSender<Submission>,
    event_rx: mpsc::UnboundedReceiver<Event>,
    join_handle: Option<JoinHandle<()>>,
}

impl Session {
    pub fn spawn(
        config: SessionConfig,
        model_client: Arc<dyn ModelClient>,
        custom_registry: Option<ToolRegistry>,
    ) -> SessionHandle {
        let (sub_tx, sub_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let session_id = Uuid::new_v4().to_string();

        let join_handle = tokio::spawn(run_submission_loop(
            session_id,
            config,
            model_client,
            custom_registry,
            sub_rx,
            event_tx,
        ));

        SessionHandle {
            sub_tx,
            event_rx,
            join_handle: Some(join_handle),
        }
    }
}

impl SessionHandle {
    pub fn from_parts(
        sub_tx: mpsc::UnboundedSender<Submission>,
        event_rx: mpsc::UnboundedReceiver<Event>,
        join_handle: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            sub_tx,
            event_rx,
            join_handle,
        }
    }

    pub fn submit(&self, op: Op) -> Result<String, SessionError> {
        let id = Uuid::new_v4().to_string();
        self.sub_tx
            .send(Submission { id: id.clone(), op })
            .map_err(|_| SessionError::ChannelClosed)?;
        Ok(id)
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        self.event_rx.recv().await
    }

    pub async fn shutdown(mut self) -> Result<(), SessionError> {
        let _ = self.submit(Op::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            handle
                .await
                .map_err(|err| SessionError::Join(err.to_string()))?;
        }
        Ok(())
    }
}
