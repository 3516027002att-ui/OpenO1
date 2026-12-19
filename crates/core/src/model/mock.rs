use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use openo1_tools::ApplyPatchMode;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::model::DeltaCallback;
use crate::model::ModelClient;
use crate::model::ModelError;
use crate::model::ModelRequest;
use crate::model::ModelResponse;

type StepFn = Box<dyn Fn(&ModelRequest) -> ModelResponse + Send + Sync>;

pub struct ScriptedMockModelClient {
    steps: Mutex<VecDeque<StepFn>>,
    requests: Mutex<Vec<ModelRequest>>,
    delay: Option<Duration>,
    apply_patch_mode: ApplyPatchMode,
}

impl Default for ScriptedMockModelClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedMockModelClient {
    pub fn new() -> Self {
        Self {
            steps: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            delay: None,
            apply_patch_mode: ApplyPatchMode::Freeform,
        }
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    pub fn with_apply_patch_mode(mut self, mode: ApplyPatchMode) -> Self {
        self.apply_patch_mode = mode;
        self
    }

    pub async fn push_response(&self, resp: ModelResponse) {
        self.steps
            .lock()
            .await
            .push_back(Box::new(move |_| resp.clone()));
    }

    pub async fn push_fn<F>(&self, f: F)
    where
        F: Fn(&ModelRequest) -> ModelResponse + Send + Sync + 'static,
    {
        self.steps.lock().await.push_back(Box::new(f));
    }

    pub async fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().await.clone()
    }
}

#[async_trait]
impl ModelClient for ScriptedMockModelClient {
    fn preferred_apply_patch_mode(&self) -> ApplyPatchMode {
        self.apply_patch_mode
    }

    async fn generate(
        &self,
        req: ModelRequest,
        on_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        self.generate_with_reasoning(req, on_delta, None, cancel)
            .await
    }

    async fn generate_with_reasoning(
        &self,
        req: ModelRequest,
        on_delta: Option<DeltaCallback>,
        on_reasoning_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        if let Some(delay) = self.delay {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ModelError::Cancelled),
                () = tokio::time::sleep(delay) => {}
            }
        }
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }

        self.requests.lock().await.push(req.clone());
        let step = self
            .steps
            .lock()
            .await
            .pop_front()
            .ok_or_else(|| ModelError::Api {
                status: 500,
                message: "ScriptedMockModelClient exhausted scripted responses".to_string(),
            })?;
        let resp = step(&req);

        for item in &resp.items {
            if let Some(cb) = &on_reasoning_delta
                && let Some(rc) = item.reasoning_text()
            {
                cb(rc.to_string());
            }
            if let Some(cb) = &on_delta
                && let Some(text) = item.message_text()
            {
                cb(text);
            }
        }
        Ok(resp)
    }
}

pub fn into_arc(client: ScriptedMockModelClient) -> Arc<ScriptedMockModelClient> {
    Arc::new(client)
}
