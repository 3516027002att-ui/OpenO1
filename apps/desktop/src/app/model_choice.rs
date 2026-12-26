//! Resolve desktop controls from the same provider order used by the daemon.
use crate::api::dto::{
    BoostRoute, ModelBinding, ModelProviderKind, ModelProviderView,
    OrchestrationProfileKind as Tier, ReasoningEffort, StoredProviderDialect, UpsertModelBinding,
    WorkModelSelection,
};
use crate::app::state::ModelsView;
use openo1_protocol::{ModelCapabilities, ProviderDialect};

pub fn model_ids(p: &ModelProviderView) -> impl Iterator<Item = &str> {
    let default = p.default_model.as_str();
    std::iter::once(default)
        .chain(
            p.models
                .iter()
                .map(String::as_str)
                .filter(move |id| *id != default),
        )
        .filter(|id| !id.trim().is_empty())
}

pub fn capabilities(provider: &ModelProviderView, id: &str) -> ModelCapabilities {
    let dialect = match provider.dialect {
        StoredProviderDialect::OpenAiResponses => ProviderDialect::OpenAiResponses,
        StoredProviderDialect::DeepSeek => ProviderDialect::DeepSeek,
        _ => ProviderDialect::OpenAiCompatible,
    };
    ModelCapabilities::for_model(
        dialect,
        &provider.base_url,
        id,
        provider.kind == ModelProviderKind::Llm && provider.supports_reasoning,
    )
}

#[derive(Clone, Copy)]
pub struct Choice<'a> {
    pub provider: &'a ModelProviderView,
    pub id: &'a str,
    pub binding: Option<&'a ModelBinding>,
}

impl Choice<'_> {
    pub fn capabilities(self) -> ModelCapabilities {
        capabilities(self.provider, self.id)
    }

    pub fn inherited(self, session: Option<ReasoningEffort>) -> Option<ReasoningEffort> {
        self.capabilities()
            .normalize(session.or_else(|| self.binding.and_then(|b| b.reasoning_effort)))
    }
}

impl ModelsView {
    pub fn chat_choice(&self) -> Option<Choice<'_>> {
        self.role_choice(&["chat", "work_standard"])
    }

    /// An explicit selection is local to this task, with no inherited
    /// temperature, output cap or reasoning setting from a different role.
    pub fn work_choice(
        &self,
        tier: Tier,
        route: Option<BoostRoute>,
        selection: Option<&WorkModelSelection>,
    ) -> Option<Choice<'_>> {
        if let Some(selection) = selection {
            let provider = self.providers.iter().find(|p| {
                p.enabled && p.kind == ModelProviderKind::Llm && p.id == selection.provider_id
            })?;
            let id = model_ids(provider).find(|id| *id == selection.model_id)?;
            return Some(Choice {
                provider,
                id,
                binding: None,
            });
        }
        if tier == Tier::Standard || (tier == Tier::Boost && route == Some(BoostRoute::Solo)) {
            return self.role_choice(&["work_standard", "chat"]);
        }
        let specialist = |role| self.role_choice(&[role, "boost_default", "work_standard", "chat"]);
        // Match the daemon's actual dispatch set. A manual specialist needs
        // only that specialist, the verifier and the synthesizer. A fallback
        // binding is not a participant if all three have explicit bindings.
        let roles: &[&str] = match (tier, route) {
            (Tier::Boost, Some(BoostRoute::Implementer)) => &["boost_implementer"],
            (Tier::Boost, Some(BoostRoute::Investigator)) => &["boost_investigator"],
            (Tier::Boost, Some(BoostRoute::MathProver)) => &["boost_math_prover"],
            (Tier::Boost, _) => &[
                "boost_implementer",
                "boost_investigator",
                "boost_math_prover",
            ],
            _ => &[
                "boost_planner",
                "boost_investigator",
                "boost_implementer",
                "boost_adversarial_critic",
                "boost_math_prover",
            ],
        };
        let base = specialist("boost_synthesizer")?;
        let same_choice = |other: Choice<'_>| {
            other.provider.id == base.provider.id
                && other.id == base.id
                && other.binding.and_then(|b| b.reasoning_effort)
                    == base.binding.and_then(|b| b.reasoning_effort)
        };
        if tier == Tier::Boost
            && route.is_none()
            && !same_choice(self.role_choice(&["work_standard", "chat"])?)
        {
            return None;
        }
        for role in roles.iter().copied().chain(["boost_verifier"]) {
            if !same_choice(specialist(role)?) {
                return None;
            }
        }
        Some(base)
    }

    fn role_choice(&self, roles: &[&str]) -> Option<Choice<'_>> {
        let available = |p: &&ModelProviderView| p.enabled && p.kind == ModelProviderKind::Llm;
        for &role in roles {
            if let Some(binding) = self.bindings.iter().find(|b| b.role == role)
                && let Some(provider) = self
                    .providers
                    .iter()
                    .filter(available)
                    .find(|p| p.id == binding.provider_id)
            {
                let id = if binding.model_id.trim().is_empty() {
                    let Some(default) = model_ids(provider).next() else {
                        continue;
                    };
                    default
                } else {
                    binding.model_id.as_str()
                };
                return Some(Choice {
                    provider,
                    id,
                    binding: Some(binding),
                });
            }
        }
        self.providers
            .iter()
            .filter(available)
            .find_map(|provider| {
                Some(Choice {
                    provider,
                    id: model_ids(provider).next()?,
                    binding: None,
                })
            })
    }

    /// Preserve an explicit draft choice while disconnected. Once we know the
    /// target, never write an incompatible draft value to a new session.
    pub fn chat_effort(&self, effort: Option<ReasoningEffort>) -> Option<ReasoningEffort> {
        let effort = effort?;
        self.chat_choice().map_or(Some(effort), |choice| {
            choice.capabilities().normalize(Some(effort))
        })
    }

    pub fn rebind_chat(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<UpsertModelBinding, &'static str> {
        let provider = self
            .providers
            .iter()
            .find(|p| {
                p.id == provider
                    && p.enabled
                    && p.kind == ModelProviderKind::Llm
                    && model_ids(p).any(|id| id == model)
            })
            .ok_or("所选模型已不可用，请重新选择。")?;
        let prev = self.bindings.iter().find(|b| b.role == "chat");
        let caps = capabilities(provider, model);
        let reasoning_effort = caps.normalize(prev.and_then(|b| b.reasoning_effort));
        Ok(UpsertModelBinding {
            role: "chat".into(),
            provider_id: provider.id.clone(),
            model_id: model.into(),
            reasoning_effort,
            temperature_bps: prev
                .and_then(|b| b.temperature_bps)
                .filter(|_| caps.allows_temperature(reasoning_effort)),
            max_output_tokens: prev
                .and_then(|b| b.max_output_tokens)
                .filter(|n| (1..=u64::from(u32::MAX)).contains(n)),
        })
    }
}
