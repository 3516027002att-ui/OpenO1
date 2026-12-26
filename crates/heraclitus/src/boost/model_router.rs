use std::collections::BTreeMap;
use std::sync::Arc;

use openo1_core::ModelClient;
use openo1_core::ModelError;
use openo1_core::ProviderConfig;
use openo1_core::create_client;
use openo1_protocol::ReasoningEffort;

use crate::types::OrchestrationPhase;
use crate::types::WorkerArchetype;

#[derive(Debug, Clone, Default)]
pub struct RouteModelOverride {
    pub model: Option<String>,
    pub provider: Option<ProviderConfig>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

#[derive(Clone)]
pub struct ResolvedModelRoute {
    pub client: Arc<dyn ModelClient>,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

/// Model router that defaults ALL `WorkerArchetype`s to reusing the user's single
/// configured `ProviderConfig` / `ModelClient`, while supporting fine-grained
/// `(WorkerArchetype, Option<OrchestrationPhase>)` config and environment overrides.
#[derive(Clone)]
pub struct ModelRouter {
    default_route: ResolvedModelRoute,
    fixed: bool,
    overrides: BTreeMap<(WorkerArchetype, Option<OrchestrationPhase>), RouteModelOverride>,
    override_clients: BTreeMap<(WorkerArchetype, Option<OrchestrationPhase>), Arc<dyn ModelClient>>,
}

impl ModelRouter {
    pub fn single_default(
        default_client: Arc<dyn ModelClient>,
        default_model: impl Into<String>,
    ) -> Self {
        Self {
            default_route: ResolvedModelRoute {
                client: default_client,
                model: default_model.into(),
                reasoning_effort: None,
                max_output_tokens: None,
                temperature: None,
            },
            fixed: false,
            overrides: BTreeMap::new(),
            override_clients: BTreeMap::new(),
        }
    }

    /// A selection made for one Work wins over all role and workflow preferences.
    pub fn fixed_for_work(
        client: Arc<dyn ModelClient>,
        model: String,
        effort: Option<ReasoningEffort>,
    ) -> Self {
        let mut router = Self::single_default(client, model);
        router.fixed = true;
        router.default_route.reasoning_effort = effort;
        router
    }

    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        if !self.fixed {
            self.default_route.model = model.into();
        }
        self
    }

    pub fn from_provider(config: ProviderConfig) -> Result<Self, ModelError> {
        let default_model = config.model.clone();
        let default_client = create_client(config)?;
        Ok(Self::single_default(default_client, default_model))
    }

    pub fn with_override(
        mut self,
        archetype: WorkerArchetype,
        phase: Option<OrchestrationPhase>,
        spec: RouteModelOverride,
    ) -> Result<Self, ModelError> {
        if let Some(ref provider) = spec.provider {
            let client = create_client(provider.clone())?;
            self.override_clients.insert((archetype, phase), client);
        }
        self.overrides.insert((archetype, phase), spec);
        Ok(self)
    }

    pub fn with_client_override(
        mut self,
        archetype: WorkerArchetype,
        phase: Option<OrchestrationPhase>,
        client: Arc<dyn ModelClient>,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffort>,
        max_output_tokens: Option<u32>,
    ) -> Self {
        self.override_clients.insert((archetype, phase), client);
        self.overrides.insert(
            (archetype, phase),
            RouteModelOverride {
                model,
                provider: None,
                reasoning_effort,
                max_output_tokens,
                temperature: None,
            },
        );
        self
    }

    /// Loads per-archetype overrides from process environment variables:
    /// - `OPENO1_MODEL_<ARCHETYPE>`
    /// - `OPENO1_REASONING_EFFORT_<ARCHETYPE>` (see `ReasoningEffort`)
    /// - `OPENO1_MAX_OUTPUT_TOKENS_<ARCHETYPE>` (`u32`)
    pub fn apply_env_overrides(self) -> Self {
        let env_map: BTreeMap<String, String> = std::env::vars().collect();
        self.apply_env_map(&env_map)
    }

    pub fn apply_env_map(mut self, env_map: &BTreeMap<String, String>) -> Self {
        let archetypes = [
            WorkerArchetype::Planner,
            WorkerArchetype::Investigator,
            WorkerArchetype::Implementer,
            WorkerArchetype::Verifier,
            WorkerArchetype::AdversarialCritic,
            WorkerArchetype::MathProver,
            WorkerArchetype::Synthesizer,
        ];
        for arch in archetypes {
            let suffix = arch.env_suffix();
            let model = env_map
                .get(&format!("OPENO1_MODEL_{suffix}"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let effort = env_map
                .get(&format!("OPENO1_REASONING_EFFORT_{suffix}"))
                .and_then(|s| parse_effort(s));
            let max_out = env_map
                .get(&format!("OPENO1_MAX_OUTPUT_TOKENS_{suffix}"))
                .and_then(|s| s.trim().parse::<u32>().ok());

            if model.is_some() || effort.is_some() || max_out.is_some() {
                let entry = self.overrides.entry((arch, None)).or_default();
                if model.is_some() {
                    entry.model = model;
                }
                if effort.is_some() {
                    entry.reasoning_effort = effort;
                }
                if max_out.is_some() {
                    entry.max_output_tokens = max_out;
                }
            }
        }
        self
    }

    pub fn resolve(
        &self,
        archetype: WorkerArchetype,
        phase: OrchestrationPhase,
    ) -> ResolvedModelRoute {
        self.resolve_with_preference(archetype, phase, None)
    }

    /// Explicit route configuration takes precedence over a role's model preference,
    /// which in turn takes precedence over the single-provider default.
    pub fn resolve_with_preference(
        &self,
        archetype: WorkerArchetype,
        phase: OrchestrationPhase,
        preferred: Option<&str>,
    ) -> ResolvedModelRoute {
        if self.fixed {
            return self.default_route.clone();
        }
        // Exact (archetype, Some(phase)) takes precedence over (archetype, None) over default.
        let exact_key = (archetype, Some(phase));
        let broad_key = (archetype, None);

        let exact_ov = self.overrides.get(&exact_key);
        // A phase with its own client is a complete binding (notably Standard
        // FastPath). Unset parameters must not leak from the Boost client.
        // Sparse phase overrides without a client still inherit role defaults.
        let broad_ov = if self.override_clients.contains_key(&exact_key) {
            None
        } else {
            self.overrides.get(&broad_key)
        };

        let client = self
            .override_clients
            .get(&exact_key)
            .or_else(|| self.override_clients.get(&broad_key))
            .cloned()
            .unwrap_or_else(|| Arc::clone(&self.default_route.client));

        let model = exact_ov
            .and_then(configured_model)
            .or_else(|| broad_ov.and_then(configured_model))
            .or_else(|| {
                preferred
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| self.default_route.model.clone());

        let reasoning_effort = exact_ov
            .and_then(|o| o.reasoning_effort)
            .or_else(|| broad_ov.and_then(|o| o.reasoning_effort));

        let max_output_tokens = exact_ov
            .and_then(|o| o.max_output_tokens)
            .or_else(|| broad_ov.and_then(|o| o.max_output_tokens));

        let temperature = exact_ov
            .and_then(|o| o.temperature)
            .or_else(|| broad_ov.and_then(|o| o.temperature));

        ResolvedModelRoute {
            client,
            model,
            reasoning_effort,
            max_output_tokens,
            temperature,
        }
    }
}

fn configured_model(spec: &RouteModelOverride) -> Option<String> {
    spec.model
        .clone()
        .or_else(|| spec.provider.as_ref().map(|p| p.model.clone()))
}

fn parse_effort(raw: &str) -> Option<ReasoningEffort> {
    ReasoningEffort::parse(&raw.trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use openo1_core::ScriptedMockModelClient;

    use super::*;

    #[test]
    fn preference_is_used_only_when_no_explicit_model_is_configured() {
        let router =
            ModelRouter::single_default(Arc::new(ScriptedMockModelClient::new()), "default")
                .with_override(
                    WorkerArchetype::Verifier,
                    None,
                    RouteModelOverride {
                        model: Some("explicit".into()),
                        ..Default::default()
                    },
                )
                .unwrap()
                .with_override(
                    WorkerArchetype::Verifier,
                    Some(OrchestrationPhase::PostSynthesisCheck),
                    RouteModelOverride {
                        model: Some("phase-explicit".into()),
                        ..Default::default()
                    },
                )
                .unwrap();

        assert_eq!(
            router
                .resolve_with_preference(
                    WorkerArchetype::Implementer,
                    OrchestrationPhase::Execution,
                    Some(" role ")
                )
                .model,
            "role"
        );
        assert_eq!(
            router
                .resolve_with_preference(
                    WorkerArchetype::Implementer,
                    OrchestrationPhase::Execution,
                    Some("  ")
                )
                .model,
            "default"
        );
        assert_eq!(
            router
                .resolve_with_preference(
                    WorkerArchetype::Verifier,
                    OrchestrationPhase::Verification,
                    Some("role")
                )
                .model,
            "explicit"
        );
        assert_eq!(
            router
                .resolve_with_preference(
                    WorkerArchetype::Verifier,
                    OrchestrationPhase::PostSynthesisCheck,
                    Some("role")
                )
                .model,
            "phase-explicit"
        );
        assert_eq!(
            router
                .resolve(WorkerArchetype::Implementer, OrchestrationPhase::Execution)
                .model,
            "default"
        );
    }

    #[test]
    fn standard_does_not_inherit_unset_boost_parameters() {
        let client = Arc::new(ScriptedMockModelClient::new());
        let router = ModelRouter::single_default(client.clone(), "base")
            .with_override(
                WorkerArchetype::Implementer,
                None,
                RouteModelOverride {
                    model: Some("boost".into()),
                    reasoning_effort: Some(ReasoningEffort::Max),
                    max_output_tokens: Some(256),
                    temperature: Some(1.2),
                    ..Default::default()
                },
            )
            .unwrap()
            .with_client_override(
                WorkerArchetype::Implementer,
                Some(OrchestrationPhase::FastPath),
                client,
                Some("base".into()),
                None,
                None,
            );
        let route = router.resolve(WorkerArchetype::Implementer, OrchestrationPhase::FastPath);
        assert_eq!(route.model, "base");
        assert_eq!(
            (
                route.reasoning_effort,
                route.temperature,
                route.max_output_tokens
            ),
            (None, None, None)
        );
    }

    #[test]
    fn model_router_defaults_to_single_provider_and_honors_env_and_phase_overrides() {
        let mock = Arc::new(ScriptedMockModelClient::new());
        let mut env = BTreeMap::new();
        env.insert("OPENO1_MODEL_VERIFIER".into(), "o3-verifier".into());
        env.insert("OPENO1_REASONING_EFFORT_VERIFIER".into(), "high".into());
        env.insert("OPENO1_MAX_OUTPUT_TOKENS_VERIFIER".into(), "4096".into());

        let router = ModelRouter::single_default(mock, "gpt-5.2-codex")
            .apply_env_map(&env)
            .with_override(
                WorkerArchetype::Verifier,
                Some(OrchestrationPhase::PostSynthesisCheck),
                RouteModelOverride {
                    max_output_tokens: Some(1024),
                    ..Default::default()
                },
            )
            .unwrap();

        // Non-overridden archetype reuses default model out of the box
        let impl_route =
            router.resolve(WorkerArchetype::Implementer, OrchestrationPhase::Execution);
        assert_eq!(impl_route.model, "gpt-5.2-codex");
        assert_eq!(impl_route.reasoning_effort, None);

        // Env-overridden Verifier uses o3-verifier + high effort + 4096
        let ver_route = router.resolve(WorkerArchetype::Verifier, OrchestrationPhase::Verification);
        assert_eq!(ver_route.model, "o3-verifier");
        assert_eq!(ver_route.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(ver_route.max_output_tokens, Some(4096));

        // Phase-specific override narrows max_output_tokens while inheriting model & effort
        let post_route = router.resolve(
            WorkerArchetype::Verifier,
            OrchestrationPhase::PostSynthesisCheck,
        );
        assert_eq!(post_route.model, "o3-verifier");
        assert_eq!(post_route.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(post_route.max_output_tokens, Some(1024));
    }
}
