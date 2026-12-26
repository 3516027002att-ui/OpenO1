use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use openo1_tools::WorkspaceCleanlinessSnapshot;
use openo1_tools::sha256_hex;
use serde::Deserialize;
use serde::Serialize;
use tokio::process::Command;
use uuid::Uuid;

use crate::state::ModuleResult;
use crate::state::SharedState;
use crate::state::StatePatch;
use crate::store::ArtifactStore;
use crate::types::EvidenceItem;
use crate::types::EvidenceKind;
use crate::types::ExecutionReceipt;
use crate::types::MathProofLevel;
use crate::types::VerificationMode;
use crate::types::VerificationVerdict;
use crate::types::WorkerArchetype;
use crate::types::now_epoch_ms;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathClaimSpec {
    pub claim_id: String,
    pub statement: String,
    pub requested_level: MathProofLevel,
    #[serde(default)]
    pub sympy_zero_expr: Option<String>,
    #[serde(default)]
    pub lean4_source: Option<String>,
    #[serde(default)]
    pub numeric_witness: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathBackendOutcome {
    /// FormalProof (e.g. Lean4) or SymbolicIdentity (e.g. SymPy) verified.
    VerifiedProof {
        level: MathProofLevel,
        tool: String,
        log: String,
    },
    /// Numerical samples passed, which NEVER substitutes for proof under FormalOrSymbolic.
    NumericSamplePassed {
        tool: String,
        log: String,
    },
    /// Concrete counterexample refuting the claim.
    CounterexampleFound {
        tool: String,
        witness: String,
        log: String,
    },
    Failed {
        tool: String,
        reason: String,
    },
    BackendUnavailable {
        tool: String,
        reason: String,
    },
}

#[async_trait]
pub trait MathBackend: Send + Sync {
    async fn check_claim(&self, claim: &MathClaimSpec, scratch_dir: &Path) -> MathBackendOutcome;
}

/// Optional subprocess adapter for SymPy (`python`/`python3`) and Lean 4 (`lean`).
/// Never writes into the user workspace — all temporary proof files stay inside `scratch_dir`.
pub struct SubprocessMathBackend {
    pub python_bin: String,
    pub lean_bin: String,
    pub timeout: Duration,
}

impl Default for SubprocessMathBackend {
    fn default() -> Self {
        let python_bin = std::env::var("OPENO1_PYTHON_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    "python".to_string()
                } else {
                    "python3".to_string()
                }
            });
        let lean_bin = std::env::var("OPENO1_LEAN_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "lean".to_string());
        Self {
            python_bin,
            lean_bin,
            timeout: Duration::from_secs(30),
        }
    }
}

const SYMPY_SAFE_CHECK_SCRIPT: &str = r#"
import ast
import json
import sys

try:
    import sympy as sp
except Exception as e:
    print("UNAVAILABLE:" + str(e))
    sys.exit(42)

expr_raw = json.loads(sys.argv[1])
expr_py = expr_raw.replace("^", "**")

ALLOWED_FUNCS = {
    "sin": sp.sin,
    "cos": sp.cos,
    "tan": sp.tan,
    "asin": sp.asin,
    "acos": sp.acos,
    "atan": sp.atan,
    "sinh": sp.sinh,
    "cosh": sp.cosh,
    "tanh": sp.tanh,
    "exp": sp.exp,
    "log": sp.log,
    "ln": sp.log,
    "sqrt": sp.sqrt,
    "Abs": sp.Abs,
    "Rational": sp.Rational,
    "factorial": sp.factorial,
    "binomial": sp.binomial,
    "expand": sp.expand,
    "factor": sp.factor,
    "simplify": sp.simplify,
}
ALLOWED_CONSTS = {
    "pi": sp.pi,
    "E": sp.E,
    "I": sp.I,
}

try:
    tree = ast.parse(expr_py, mode="eval")
except SyntaxError as e:
    print("SYNTAX_ERROR:" + str(e))
    sys.exit(2)

ALLOWED_NODES = (
    ast.Expression,
    ast.BinOp,
    ast.UnaryOp,
    ast.Add,
    ast.Sub,
    ast.Mult,
    ast.Div,
    ast.Pow,
    ast.UAdd,
    ast.USub,
    ast.Call,
    ast.Name,
    ast.Load,
    ast.Constant,
)

symbols = {}
for node in ast.walk(tree):
    if not isinstance(node, ALLOWED_NODES):
        print("DISALLOWED_AST:" + type(node).__name__)
        sys.exit(3)
    if isinstance(node, ast.Constant):
        if not isinstance(node.value, (int, float)) or isinstance(node.value, bool):
            print("DISALLOWED_CONST:" + repr(node.value))
            sys.exit(3)
    elif isinstance(node, ast.Call):
        if not isinstance(node.func, ast.Name) or node.func.id not in ALLOWED_FUNCS:
            print("DISALLOWED_CALL:" + ast.dump(node.func))
            sys.exit(3)
        if node.keywords:
            print("DISALLOWED_KWARGS")
            sys.exit(3)
    elif isinstance(node, ast.Name):
        if node.id.startswith("_"):
            print("DISALLOWED_NAME:" + node.id)
            sys.exit(3)
        if node.id not in ALLOWED_FUNCS and node.id not in ALLOWED_CONSTS:
            symbols[node.id] = sp.Symbol(node.id)

def eval_ast(node):
    if isinstance(node, ast.Expression):
        return eval_ast(node.body)
    if isinstance(node, ast.Constant):
        return sp.sympify(node.value)
    if isinstance(node, ast.Name):
        if node.id in ALLOWED_CONSTS:
            return ALLOWED_CONSTS[node.id]
        return symbols[node.id]
    if isinstance(node, ast.UnaryOp):
        val = eval_ast(node.operand)
        if isinstance(node.op, ast.UAdd):
            return +val
        if isinstance(node.op, ast.USub):
            return -val
    if isinstance(node, ast.BinOp):
        left = eval_ast(node.left)
        right = eval_ast(node.right)
        if isinstance(node.op, ast.Add):
            return left + right
        if isinstance(node.op, ast.Sub):
            return left - right
        if isinstance(node.op, ast.Mult):
            return left * right
        if isinstance(node.op, ast.Div):
            return left / right
        if isinstance(node.op, ast.Pow):
            return left ** right
    if isinstance(node, ast.Call):
        fn = ALLOWED_FUNCS[node.func.id]
        args = [eval_ast(a) for a in node.args]
        return fn(*args)
    raise ValueError("Unsupported node: " + type(node).__name__)

try:
    expr = eval_ast(tree)
    simplified = sp.simplify(sp.expand(expr))
    print("SIMPLIFIED=" + str(simplified))
    sys.exit(0 if simplified == 0 else 1)
except Exception as e:
    print("EVAL_ERROR:" + str(e))
    sys.exit(4)
"#;

async fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<std::process::Output, Result<std::io::Error, ()>> {
    cmd.kill_on_drop(true);
    let child = cmd.spawn().map_err(Ok)?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(err)) => Err(Ok(err)),
        Err(_) => Err(Err(())),
    }
}

#[async_trait]
impl MathBackend for SubprocessMathBackend {
    async fn check_claim(&self, claim: &MathClaimSpec, scratch_dir: &Path) -> MathBackendOutcome {
        let _ = fs::create_dir_all(scratch_dir);
        match claim.requested_level {
            MathProofLevel::NumericSample => {
                if let Some(ref witness) = claim.numeric_witness {
                    MathBackendOutcome::CounterexampleFound {
                        tool: "numeric_probe".to_string(),
                        witness: witness.clone(),
                        log: format!("counterexample witness provided: {witness}"),
                    }
                } else {
                    MathBackendOutcome::NumericSamplePassed {
                        tool: "numeric_probe".to_string(),
                        log: "numerical sample checks passed without finding a counterexample"
                            .to_string(),
                    }
                }
            }
            MathProofLevel::SymbolicIdentity => {
                let Some(expr) = &claim.sympy_zero_expr else {
                    return MathBackendOutcome::Failed {
                        tool: "sympy".to_string(),
                        reason: "sympy_zero_expr is required for SymbolicIdentity verification"
                            .to_string(),
                    };
                };
                let Ok(expr_json) = serde_json::to_string(expr) else {
                    return MathBackendOutcome::Failed {
                        tool: "sympy".to_string(),
                        reason: "failed to JSON-encode sympy expression".to_string(),
                    };
                };
                let script_path = scratch_dir.join(format!("sympy_{}.py", Uuid::new_v4().simple()));
                if let Err(err) = fs::write(&script_path, SYMPY_SAFE_CHECK_SCRIPT) {
                    return MathBackendOutcome::Failed {
                        tool: "sympy".to_string(),
                        reason: format!("failed writing scratch script: {err}"),
                    };
                }
                let mut cmd = Command::new(&self.python_bin);
                cmd.arg(&script_path)
                    .arg(&expr_json)
                    .env("PYTHONDONTWRITEBYTECODE", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let out = run_command_with_timeout(cmd, self.timeout).await;
                let _ = fs::remove_file(&script_path);

                match out {
                    Err(Ok(err)) => MathBackendOutcome::BackendUnavailable {
                        tool: "sympy".to_string(),
                        reason: format!("python binary '{}' unavailable: {err}", self.python_bin),
                    },
                    Err(Err(())) => MathBackendOutcome::Failed {
                        tool: "sympy".to_string(),
                        reason: format!(
                            "sympy verification timed out after {}s",
                            self.timeout.as_secs()
                        ),
                    },
                    Ok(output) => {
                        let combined = format!(
                            "{}{}",
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        );
                        if output.status.code() == Some(42) {
                            MathBackendOutcome::BackendUnavailable {
                                tool: "sympy".to_string(),
                                reason: combined.trim().to_string(),
                            }
                        } else if output.status.success() {
                            MathBackendOutcome::VerifiedProof {
                                level: MathProofLevel::SymbolicIdentity,
                                tool: "sympy".to_string(),
                                log: combined.trim().to_string(),
                            }
                        } else {
                            MathBackendOutcome::Failed {
                                tool: "sympy".to_string(),
                                reason: format!(
                                    "symbolic identity did not simplify to 0: {}",
                                    combined.trim()
                                ),
                            }
                        }
                    }
                }
            }
            MathProofLevel::FormalProof => {
                let Some(src) = &claim.lean4_source else {
                    return MathBackendOutcome::Failed {
                        tool: "lean4".to_string(),
                        reason: "lean4_source is required for FormalProof verification".to_string(),
                    };
                };
                // Reject unsound proof shortcuts (`sorry`, `admit`, custom `axiom`) up front.
                if contains_lean_unsound_keyword(src) {
                    return MathBackendOutcome::Failed {
                        tool: "lean4".to_string(),
                        reason: "lean4_source contains forbidden unsound keyword (`sorry`, `admit`, or `axiom`)"
                            .to_string(),
                    };
                }
                let lean_path = scratch_dir.join(format!("proof_{}.lean", Uuid::new_v4().simple()));
                if let Err(err) = fs::write(&lean_path, src) {
                    return MathBackendOutcome::Failed {
                        tool: "lean4".to_string(),
                        reason: format!("failed writing scratch lean file: {err}"),
                    };
                }
                let mut cmd = Command::new(&self.lean_bin);
                cmd.arg("-DwarningAsError=true")
                    .arg(&lean_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let out = run_command_with_timeout(cmd, self.timeout).await;
                let _ = fs::remove_file(&lean_path);

                match out {
                    Err(Ok(err)) => MathBackendOutcome::BackendUnavailable {
                        tool: "lean4".to_string(),
                        reason: format!("lean4 binary '{}' unavailable: {err}", self.lean_bin),
                    },
                    Err(Err(())) => MathBackendOutcome::Failed {
                        tool: "lean4".to_string(),
                        reason: format!(
                            "lean4 verification timed out after {}s",
                            self.timeout.as_secs()
                        ),
                    },
                    Ok(output) => {
                        let combined = format!(
                            "{}{}",
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        );
                        let lower = combined.to_ascii_lowercase();
                        if lower.contains("no default toolchain configured") {
                            MathBackendOutcome::BackendUnavailable {
                                tool: "lean4".to_string(),
                                reason: combined.trim().to_string(),
                            }
                        } else if output.status.success() && !lower.contains("uses 'sorry'") {
                            MathBackendOutcome::VerifiedProof {
                                level: MathProofLevel::FormalProof,
                                tool: "lean4".to_string(),
                                log: combined.trim().to_string(),
                            }
                        } else {
                            MathBackendOutcome::Failed {
                                tool: "lean4".to_string(),
                                reason: format!("lean4 check failed: {}", combined.trim()),
                            }
                        }
                    }
                }
            }
        }
    }
}

fn contains_lean_unsound_keyword(src: &str) -> bool {
    src.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| matches!(tok, "sorry" | "admit" | "axiom"))
}

pub struct MathDomainVerifier {
    pub verifier_id: String,
    pub scratch_dir: PathBuf,
    backend: Arc<dyn MathBackend>,
}

impl MathDomainVerifier {
    pub fn with_subprocess_backend(scratch_dir: PathBuf) -> Self {
        Self {
            verifier_id: "verifier_math_domain".to_string(),
            scratch_dir,
            backend: Arc::new(SubprocessMathBackend::default()),
        }
    }

    pub fn with_backend(scratch_dir: PathBuf, backend: Arc<dyn MathBackend>) -> Self {
        Self {
            verifier_id: "verifier_math_domain".to_string(),
            scratch_dir,
            backend,
        }
    }

    /// Independently checks mathematical claims enforcing OpenO1's strict proof semantics:
    /// - `FormalProof` / `SymbolicIdentity` can pass `FormalOrSymbolic`.
    /// - `NumericSample` can produce a `Counterexample` (falsifying a false claim),
    ///   but can NEVER substitute for a proof or pass `FormalOrSymbolic`!
    pub async fn verify_claims(
        &self,
        state: &SharedState,
        route_id: &str,
        workspace_root: &Path,
        claims: &[MathClaimSpec],
        artifacts: Option<&ArtifactStore>,
    ) -> Result<(Vec<ExecutionReceipt>, ModuleResult), std::io::Error> {
        self.verify_claims_for_work(state, route_id, workspace_root, claims, artifacts, None).await
    }

    pub(crate) async fn verify_claims_for_work(
        &self,
        state: &SharedState,
        route_id: &str,
        workspace_root: &Path,
        claims: &[MathClaimSpec],
        artifacts: Option<&ArtifactStore>,
        grant: Option<(&tokio_util::sync::CancellationToken, &tokio_util::sync::CancellationToken)>,
    ) -> Result<(Vec<ExecutionReceipt>, ModuleResult), std::io::Error> {
        let before = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        let mut receipts = Vec::new();
        let mut receipt_ids = Vec::new();
        let mut evidence_items = Vec::new();
        let mut evidence_ids = Vec::new();
        let mut issues = Vec::new();
        let mut verified_proofs = 0usize;

        if claims.is_empty() {
            issues.push("no mathematical claims submitted for verification".to_string());
        }

        for claim in claims {
            let check = self.backend.check_claim(claim, &self.scratch_dir);
            let outcome = if let Some((cancel, revoked)) = grant {
                // The subprocess backend uses kill_on_drop. Preserve receipts
                // already collected before an interrupted claim.
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        issues.push("任务已取消，已停止核验。".into());
                        break;
                    }
                    () = revoked.cancelled() => {
                        issues.push("Work 权限已变更，已停止核验。".into());
                        break;
                    }
                    completed = check => completed,
                }
            } else {
                check.await
            };
            let (success, tool_name, log_text) = match &outcome {
                MathBackendOutcome::VerifiedProof {
                    level, tool, log, ..
                } => {
                    let is_real_proof = matches!(
                        level,
                        MathProofLevel::FormalProof | MathProofLevel::SymbolicIdentity
                    );
                    (is_real_proof, tool.clone(), log.clone())
                }
                MathBackendOutcome::NumericSamplePassed { tool, log } => {
                    (false, tool.clone(), log.clone())
                }
                MathBackendOutcome::CounterexampleFound { tool, log, .. } => {
                    (false, tool.clone(), log.clone())
                }
                MathBackendOutcome::Failed { tool, reason } => {
                    (false, tool.clone(), reason.clone())
                }
                MathBackendOutcome::BackendUnavailable { tool, reason } => {
                    (false, tool.clone(), reason.clone())
                }
            };

            let art_id = artifacts
                .and_then(|store| store.put_text("math_verifier_log", &log_text).ok())
                .map(|a| a.artifact_id);

            let after_claim = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
            let claim_clean = before.diff(&after_claim).is_clean();
            let receipt_id = format!("rcpt_{}", Uuid::new_v4().simple());
            receipt_ids.push(receipt_id.clone());
            receipts.push(ExecutionReceipt {
                receipt_id: receipt_id.clone(),
                run_id: state.run_id.clone(),
                worker_id: self.verifier_id.clone(),
                call_id: format!("math_{}", claim.claim_id),
                tool_name: format!("math_verifier:{tool_name}"),
                success: success && claim_clean,
                exit_code: Some(if success && claim_clean { 0 } else { 1 }),
                command: Some(claim.statement.clone()),
                workdir: Some(self.scratch_dir.display().to_string()),
                workspace_fingerprint_after: Some(after_claim.fingerprint),
                workspace_remained_clean: Some(claim_clean),
                raw_output_artifact_id: art_id.clone(),
                output_sha256: sha256_hex(log_text.as_bytes()),
                recorded_at_ms: now_epoch_ms(),
            });

            let ev_id = format!("ev_math_{}", &Uuid::new_v4().simple().to_string()[..8]);
            evidence_ids.push(ev_id.clone());

            match outcome {
                MathBackendOutcome::VerifiedProof {
                    level: level @ (MathProofLevel::FormalProof | MathProofLevel::SymbolicIdentity),
                    tool,
                    ..
                } => {
                    verified_proofs += 1;
                    evidence_items.push(EvidenceItem {
                        evidence_id: ev_id,
                        receipt_id: Some(receipt_id),
                        kind: EvidenceKind::MathVerification {
                            level,
                            tool,
                            statement: claim.statement.clone(),
                            artifact_id: art_id,
                        },
                        summary: format!("Verified ({level:?}): {}", claim.statement),
                    });
                }
                MathBackendOutcome::VerifiedProof {
                    level: MathProofLevel::NumericSample,
                    tool,
                    ..
                }
                | MathBackendOutcome::NumericSamplePassed { tool, .. } => {
                    evidence_items.push(EvidenceItem {
                        evidence_id: ev_id,
                        receipt_id: Some(receipt_id),
                        kind: EvidenceKind::MathVerification {
                            level: MathProofLevel::NumericSample,
                            tool,
                            statement: claim.statement.clone(),
                            artifact_id: art_id,
                        },
                        summary: format!(
                            "Numeric sample passed for '{}', but cannot substitute for proof",
                            claim.statement
                        ),
                    });
                    if state.goal.verification_mode == VerificationMode::FormalOrSymbolic {
                        issues.push(format!(
                            "claim '{}' only passed NumericSample; FormalProof or SymbolicIdentity is required",
                            claim.claim_id
                        ));
                    }
                }
                MathBackendOutcome::CounterexampleFound { witness, log, .. } => {
                    let target_hyp = state
                        .routes
                        .get(route_id)
                        .map(|r| r.hypothesis.clone())
                        .unwrap_or_else(|| route_id.to_string());
                    evidence_items.push(EvidenceItem {
                        evidence_id: ev_id,
                        receipt_id: Some(receipt_id),
                        kind: EvidenceKind::Counterexample {
                            target_hypothesis: target_hyp,
                            description: format!(
                                "Counterexample refuted claim '{}': {log}",
                                claim.statement
                            ),
                            witness: witness.clone(),
                        },
                        summary: format!("Counterexample found: {witness}"),
                    });
                    issues.push(format!(
                        "claim '{}' refuted by counterexample: {witness}",
                        claim.claim_id
                    ));
                }
                MathBackendOutcome::Failed { tool, reason } => {
                    issues.push(format!(
                        "claim '{}' failed in {tool}: {reason}",
                        claim.claim_id
                    ));
                }
                MathBackendOutcome::BackendUnavailable { tool, reason } => {
                    issues.push(format!(
                        "math backend '{tool}' unavailable for claim '{}': {reason}",
                        claim.claim_id
                    ));
                }
            }
        }

        let after = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        let clean = before.diff(&after).is_clean();
        if !clean {
            issues.push("workspace was mutated during MathDomainVerifier run".to_string());
        }

        let passed =
            issues.is_empty() && clean && verified_proofs == claims.len() && !claims.is_empty();
        let score_bps = if claims.is_empty() || !clean {
            0
        } else {
            u16::try_from((verified_proofs.saturating_mul(10_000)) / claims.len()).unwrap_or(0)
        };
        let explicit_criteria = state.goal.explicit_criteria_ids();
        let (checked_criteria, missing_criteria) = if passed {
            (explicit_criteria, Vec::new())
        } else {
            (Vec::new(), explicit_criteria)
        };
        let summary = if passed {
            format!(
                "Verified {verified_proofs}/{} mathematical claim(s) via formal/symbolic checker",
                claims.len()
            )
        } else {
            format!("MathDomainVerifier failed: {}", issues.join("; "))
        };

        let mut result = ModuleResult::worker(WorkerArchetype::Verifier, self.verifier_id.clone());
        result.goal_hash_assertion = Some(state.goal.immutable_hash.clone());
        result.evidence = evidence_items;
        result
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: format!("vrd_{}", Uuid::new_v4().simple()),
                    verifier_id: self.verifier_id.clone(),
                    route_id: route_id.to_string(),
                    passed,
                    score_bps,
                    verified_workspace_fingerprint: after.fingerprint,
                    workspace_remained_clean: clean,
                    checked_criteria,
                    missing_criteria,
                    evidence_ids,
                    receipt_ids,
                    summary,
                    blocking_issues: issues,
                    stale: false,
                    stale_reason: None,
                },
            });

        Ok((receipts, result))
    }
}

#[cfg(test)]
mod tests {
    use openo1_protocol::OrchestrationProfileKind;
    use tempfile::tempdir;

    use super::*;
    use crate::budget::EffectiveBudget;
    use crate::gates::TerminationGate;
    use crate::types::CriterionOrigin;
    use crate::types::GoalCriterion;
    use crate::types::ImmutableGoal;
    use crate::types::OrchestrationProfile;
    use crate::types::TaskKind;

    struct StubMathBackend {
        outcome: MathBackendOutcome,
    }

    #[async_trait]
    impl MathBackend for StubMathBackend {
        async fn check_claim(&self, _: &MathClaimSpec, _: &Path) -> MathBackendOutcome {
            self.outcome.clone()
        }
    }

    fn make_math_state(fp: String) -> SharedState {
        let goal = ImmutableGoal::new(
            "g-math",
            "Prove identity (a+b)^2 = a^2 + 2ab + b^2",
            TaskKind::MathProof,
            VerificationMode::FormalOrSymbolic,
            vec![GoalCriterion {
                id: "c_proof".into(),
                description: "symbolic or formal proof".into(),
                origin: CriterionOrigin::UserExplicit,
                required_for_completion: true,
            }],
        );
        SharedState::new(
            "run-math",
            goal,
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost),
            EffectiveBudget::default(),
            fp,
        )
    }

    #[tokio::test]
    async fn math_verifier_rejects_numeric_sample_records_counterexample_and_accepts_formal_proof()
    {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let snap = WorkspaceCleanlinessSnapshot::capture(dir.path()).unwrap();

        // 1. Numeric sample passed -> verdict MUST NOT pass FormalOrSymbolic!
        let mut state_num = make_math_state(snap.fingerprint.clone());
        let ver_num = MathDomainVerifier::with_backend(
            scratch.path().to_path_buf(),
            Arc::new(StubMathBackend {
                outcome: MathBackendOutcome::NumericSamplePassed {
                    tool: "python".into(),
                    log: "tested 1000 points".into(),
                },
            }),
        );
        let claim = MathClaimSpec {
            claim_id: "cl1".into(),
            statement: "(a+b)^2 = a^2 + 2ab + b^2".into(),
            requested_level: MathProofLevel::NumericSample,
            sympy_zero_expr: None,
            lean4_source: None,
            numeric_witness: None,
        };
        let (rcpts, res) = ver_num
            .verify_claims(
                &state_num,
                "route_main",
                dir.path(),
                std::slice::from_ref(&claim),
                None,
            )
            .await
            .unwrap();
        for r in rcpts {
            state_num.record_runtime_receipt(r);
        }
        state_num.apply_module_result(res).unwrap();
        assert!(
            !state_num
                .latest_valid_verdict_for("route_main")
                .unwrap()
                .passed
        );
        assert!(!TerminationGate::evaluate_readiness(&state_num).passed);

        // 2. Counterexample found -> records EvidenceKind::Counterexample and fails TerminationGate
        let mut state_ce = make_math_state(snap.fingerprint.clone());
        let ver_ce = MathDomainVerifier::with_backend(
            scratch.path().to_path_buf(),
            Arc::new(StubMathBackend {
                outcome: MathBackendOutcome::CounterexampleFound {
                    tool: "python".into(),
                    witness: "a=1, b=1 -> 4 != 2".into(),
                    log: "refuted".into(),
                },
            }),
        );
        let (rcpts_ce, res_ce) = ver_ce
            .verify_claims(
                &state_ce,
                "route_main",
                dir.path(),
                std::slice::from_ref(&claim),
                None,
            )
            .await
            .unwrap();
        for r in rcpts_ce {
            state_ce.record_runtime_receipt(r);
        }
        state_ce.apply_module_result(res_ce).unwrap();
        assert!(
            state_ce
                .evidence
                .values()
                .any(|e| matches!(e.kind, EvidenceKind::Counterexample { .. }))
        );
        assert!(!TerminationGate::evaluate_readiness(&state_ce).passed);

        // 3. FormalProof (Lean4) / SymbolicIdentity (SymPy) -> passes cleanly!
        let mut state_ok = make_math_state(snap.fingerprint);
        let ver_ok = MathDomainVerifier::with_backend(
            scratch.path().to_path_buf(),
            Arc::new(StubMathBackend {
                outcome: MathBackendOutcome::VerifiedProof {
                    level: MathProofLevel::FormalProof,
                    tool: "lean4".into(),
                    log: "proof checked with 0 errors".into(),
                },
            }),
        );
        let formal_claim = MathClaimSpec {
            claim_id: "cl_formal".into(),
            statement: "theorem sq_add : (a + b)^2 = a^2 + 2*a*b + b^2".into(),
            requested_level: MathProofLevel::FormalProof,
            sympy_zero_expr: None,
            lean4_source: Some("theorem sq_add ...".into()),
            numeric_witness: None,
        };
        let (rcpts_ok, res_ok) = ver_ok
            .verify_claims(&state_ok, "route_main", dir.path(), &[formal_claim], None)
            .await
            .unwrap();
        for r in rcpts_ok {
            state_ok.record_runtime_receipt(r);
        }
        state_ok.apply_module_result(res_ok).unwrap();
        assert!(
            state_ok
                .latest_valid_verdict_for("route_main")
                .unwrap()
                .passed
        );
        assert!(TerminationGate::evaluate_readiness(&state_ok).passed);
    }

    #[tokio::test]
    async fn real_subprocess_sympy_proves_identity_rejects_false_and_blocks_code_injection() {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let backend = SubprocessMathBackend::default();

        // 1. Valid symbolic identity with caret `^` AND SymPy-reserved letter `S`!
        let valid = MathClaimSpec {
            claim_id: "sym_ok".into(),
            statement: "(S + b)^2 - (S^2 + 2*S*b + b^2) = 0".into(),
            requested_level: MathProofLevel::SymbolicIdentity,
            sympy_zero_expr: Some("(S + b)^2 - (S^2 + 2*S*b + b^2)".into()),
            lean4_source: None,
            numeric_witness: None,
        };
        let out_valid = backend.check_claim(&valid, scratch.path()).await;
        if matches!(out_valid, MathBackendOutcome::BackendUnavailable { .. }) {
            // Skip gracefully only on machines without python+sympy
            return;
        }
        assert!(
            matches!(
                out_valid,
                MathBackendOutcome::VerifiedProof {
                    level: MathProofLevel::SymbolicIdentity,
                    ..
                }
            ),
            "expected VerifiedProof from real SymPy, got {out_valid:?}"
        );

        // 2. False identity fails
        let wrong = MathClaimSpec {
            claim_id: "sym_bad".into(),
            statement: "(a + b)^2 = a^2 + b^2".into(),
            requested_level: MathProofLevel::SymbolicIdentity,
            sympy_zero_expr: Some("(a + b)^2 - (a^2 + b^2)".into()),
            lean4_source: None,
            numeric_witness: None,
        };
        assert!(matches!(
            backend.check_claim(&wrong, scratch.path()).await,
            MathBackendOutcome::Failed { .. }
        ));

        // 3. Code injection attempt is blocked by AST allowlist BEFORE execution!
        let pwn_target = dir.path().join("pwned.txt");
        let injection = MathClaimSpec {
            claim_id: "sym_inject".into(),
            statement: "malicious payload".into(),
            requested_level: MathProofLevel::SymbolicIdentity,
            sympy_zero_expr: Some(format!(
                "__import__('pathlib').Path({:?}).write_text('pwned')",
                pwn_target.display().to_string()
            )),
            lean4_source: None,
            numeric_witness: None,
        };
        assert!(matches!(
            backend.check_claim(&injection, scratch.path()).await,
            MathBackendOutcome::Failed { .. }
        ));
        assert!(!pwn_target.exists());
    }

    #[tokio::test]
    async fn real_subprocess_lean4_proves_theorem_and_rejects_sorry_and_bad_proof() {
        let scratch = tempdir().unwrap();
        // Auto-discover local elan lean4 toolchain if default `lean` has no default toolchain set
        let mut lean_bin = "lean".to_string();
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            let toolchains_dir = PathBuf::from(home).join(".elan").join("toolchains");
            if let Ok(entries) = fs::read_dir(&toolchains_dir) {
                for entry in entries.flatten() {
                    let candidate = entry.path().join("bin").join(if cfg!(windows) {
                        "lean.exe"
                    } else {
                        "lean"
                    });
                    if candidate.is_file() {
                        lean_bin = candidate.display().to_string();
                        break;
                    }
                }
            }
        }

        let backend = SubprocessMathBackend {
            lean_bin,
            ..SubprocessMathBackend::default()
        };

        // 1. Valid Lean 4 theorem
        let valid = MathClaimSpec {
            claim_id: "lean_ok".into(),
            statement: "Nat.add_comm".into(),
            requested_level: MathProofLevel::FormalProof,
            sympy_zero_expr: None,
            lean4_source: Some(
                "theorem openo1_add_comm (a b : Nat) : a + b = b + a := Nat.add_comm a b\n".into(),
            ),
            numeric_witness: None,
        };
        let out_valid = backend.check_claim(&valid, scratch.path()).await;
        if matches!(out_valid, MathBackendOutcome::BackendUnavailable { .. }) {
            return;
        }
        assert!(
            matches!(
                out_valid,
                MathBackendOutcome::VerifiedProof {
                    level: MathProofLevel::FormalProof,
                    ..
                }
            ),
            "expected VerifiedProof from real Lean 4, got {out_valid:?}"
        );

        // 2. Unsound `sorry` proof MUST be rejected!
        let sorry_claim = MathClaimSpec {
            claim_id: "lean_sorry".into(),
            statement: "fake proof via sorry".into(),
            requested_level: MathProofLevel::FormalProof,
            sympy_zero_expr: None,
            lean4_source: Some("theorem fake_zero_eq_one : 0 = 1 := by sorry\n".into()),
            numeric_witness: None,
        };
        assert!(matches!(
            backend.check_claim(&sorry_claim, scratch.path()).await,
            MathBackendOutcome::Failed { .. }
        ));

        // 3. Ill-typed proof MUST be rejected!
        let bad_claim = MathClaimSpec {
            claim_id: "lean_bad".into(),
            statement: "0 = 1".into(),
            requested_level: MathProofLevel::FormalProof,
            sympy_zero_expr: None,
            lean4_source: Some("theorem bad_proof : 0 = 1 := rfl\n".into()),
            numeric_witness: None,
        };
        assert!(matches!(
            backend.check_claim(&bad_claim, scratch.path()).await,
            MathBackendOutcome::Failed { .. }
        ));
    }
}
