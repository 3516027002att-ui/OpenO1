use crate::types::ImmutableGoal;
use crate::types::NegativeMemoryEntry;
use crate::types::WorkPacket;
use crate::types::WorkerArchetype;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptFragment {
    pub source: String,
    pub priority: u8,
    pub content: String,
}

#[derive(Debug, Default, Clone)]
pub struct PromptAssembler {
    extra_fragments: Vec<PromptFragment>,
}

impl PromptAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fragment(mut self, fragment: PromptFragment) -> Self {
        self.extra_fragments.push(fragment);
        self
    }

    pub fn assemble(
        &self,
        goal: &ImmutableGoal,
        packet: &WorkPacket,
        negative_memory: &[NegativeMemoryEntry],
    ) -> String {
        self.assemble_view(Some(goal), packet, negative_memory)
    }

    /// Nested invocations receive only their packet, not a mutable copy of the
    /// root goal, sibling reports, or the parent's negative memory.
    pub(crate) fn assemble_view(
        &self,
        goal: Option<&ImmutableGoal>,
        packet: &WorkPacket,
        negative_memory: &[NegativeMemoryEntry],
    ) -> String {
        let mut fragments = Vec::new();

        fragments.push(PromptFragment {
            source: "core.runtime_discipline".to_string(),
            priority: 10,
            content: "\
You are operating inside OpenO1's Heraclitus Agentic Reasoning Runtime.
- The central runtime owns shared state, receipts, verification gates, and completion authority.
- Never fabricate tool outputs or receipt IDs; cite ONLY `[runtime_receipt_id: rcpt_...]` values observed in tool responses.
- You cannot self-approve final completion; submit structured outputs via your designated control tool."
                .to_string(),
        });

        fragments.push(PromptFragment {
            source: format!("archetype.{}", packet.archetype.as_str()),
            priority: 20,
            content: archetype_instruction(packet.archetype).to_string(),
        });

        if let Some(goal) = goal {
            let criteria_lines: Vec<String> = goal
                .criteria
                .iter()
                .map(|c| format!("- [{}] ({:?}) {}", c.id, c.origin, c.description))
                .collect();
            fragments.push(PromptFragment {
            source: "task.immutable_goal".to_string(),
            priority: 30,
            content: format!(
                "Immutable Goal (hash={}):\n{}\nTaskKind: {:?} | VerificationMode: {:?}\nCriteria:\n{}",
                &goal.immutable_hash[..12.min(goal.immutable_hash.len())],
                goal.raw_prompt,
                goal.task_kind,
                goal.verification_mode,
                criteria_lines.join("\n")
            ),
        });
        }
        let constraints_text = if packet.constraints.is_empty() {
            "None".to_string()
        } else {
            packet
                .constraints
                .iter()
                .map(|c| format!("- {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let allowed_tools: Vec<&str> = packet
            .tool_scope
            .allowed_tools
            .iter()
            .map(String::as_str)
            .collect();
        fragments.push(PromptFragment {
            source: "task.work_packet".to_string(),
            priority: 40,
            content: format!(
                "WorkPacket {} (route={}, node={}):\nObjective: {}\nContext Brief: {}\nConstraints:\n{}\nAllowed Tools (Tier {:?}): {}",
                packet.packet_id,
                packet.route_id,
                packet.node_id,
                packet.objective,
                packet.context_brief,
                constraints_text,
                packet.tool_scope.execution_tier,
                allowed_tools.join(", ")
            ),
        });

        if !negative_memory.is_empty() {
            let mem_lines: Vec<String> = negative_memory
                .iter()
                .rev()
                .take(8)
                .map(|m| format!("- [{}] {} ({})", m.route_id, m.reason, m.failure_kind))
                .collect();
            fragments.push(PromptFragment {
                source: "runtime.negative_memory".to_string(),
                priority: 50,
                content: format!(
                    "Negative Memory (DO NOT repeat these previously failed approaches):\n{}",
                    mem_lines.join("\n")
                ),
            });
        }

        fragments.extend(self.extra_fragments.iter().cloned());
        fragments.sort_by_key(|f| (f.priority, f.source.clone()));

        fragments
            .into_iter()
            .map(|f| format!("<!-- fragment: {} -->\n{}", f.source, f.content))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

fn archetype_instruction(archetype: WorkerArchetype) -> &'static str {
    match archetype {
        WorkerArchetype::Planner => {
            "Role: Planner. Produce an explicit ProblemMap via `submit_problem_map` identifying objectives, unknowns, competing hypotheses, evidence needs, verification needs, and independent branches (or single_branch_justification)."
        }
        WorkerArchetype::Investigator => {
            "Role: Investigator (read-only). Inspect files and produce evidence-backed citations. Submit your findings via `submit_worker_report` with mandatory `remaining_gaps`."
        }
        WorkerArchetype::Implementer => {
            "Role: Implementer. Apply targeted edits strictly within your leased writable paths, record real tool receipts, and submit via `submit_worker_report` with mandatory `remaining_gaps`. You cannot approve your own work."
        }
        WorkerArchetype::Verifier => {
            "Role: Independent Verifier. Independently check claims, tests, or proofs without mutating workspace files. Submit your judgement via `submit_verification_verdict` citing authentic receipt IDs."
        }
        WorkerArchetype::AdversarialCritic => {
            "Role: Adversarial Critic. Actively search for counterexamples, edge cases, unverified assumptions, and hidden regressions."
        }
        WorkerArchetype::MathProver => {
            "Role: Math Prover. Construct formal or symbolic derivations. Numeric samples may only falsify hypotheses via counterexamples, never establish a proof. Submit via `submit_worker_report`."
        }
        WorkerArchetype::Synthesizer => {
            "Role: Synthesizer. Produce a concise, honest user-facing answer grounded strictly in verified evidence and runtime receipts. Never omit unresolved blockers or fabricate citations."
        }
    }
}
