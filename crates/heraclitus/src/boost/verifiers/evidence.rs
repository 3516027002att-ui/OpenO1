//! Ordinary Boost only. Receipts are scoped to a dispatch, never to a
//! persistent worker ID (the same specialist can run several repair rounds).

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path};

use openo1_tools::{Sha256Hasher, VerificationShellPolicy, sha256_file_streaming, sha256_hex};

use super::CitationInputs;
use crate::boost::engine::citation_reports;
use crate::state::{ModuleResult, SharedState, StatePatch};
use crate::store::ArtifactStore;
use crate::types::{
    EvidenceItem, EvidenceKind, ExecutionReceipt, MathProofLevel, TaskKind, VerificationMode,
    VerificationVerdict, WorkerReport,
};

/// Run after the host recorded verifier receipts but before applying the
/// proposed verdict. Never promote a failing verdict or fill criteria for a model.
pub(in crate::boost) fn enforce_boost_evidence(
    state: &SharedState,
    result: &mut ModuleResult,
    verifier_receipt_ids: &[String],
) {
    if !state.is_boost() {
        return;
    }
    let reports = citation_reports(state, &state.active_route_id).unwrap_or_default();
    let mut issues = Vec::new();
    let inputs = CitationInputs::for_reports(state, &state.active_route_id, &reports, &mut issues);
    if let [report] = reports.as_slice() {
        for gap in &report.remaining_gaps {
            issues.push(if gap.trim().is_empty() {
                "专员提交了空白缺口，请说明未完成项，或在全部完成时提交空数组。".into()
            } else {
                gap.clone()
            });
        }
        for blocker in report.blockers.iter().filter(|b| !b.resolved) {
            issues.push(format!("专员报告阻塞，{}", blocker.description));
        }
    } else if !reports.is_empty() {
        issues.push("本轮须有一份完整的专员报告。".into());
    }

    let verifier_receipts: HashSet<_> = verifier_receipt_ids
        .iter()
        .filter_map(|id| {
            let r = state.runtime_receipts.get(id)?;
            let authorized = r.worker_id == result.producer_id
                || match state.goal.verification_mode {
                    VerificationMode::CodeAndTests => r.worker_id == super::CODE_VERIFIER_ID,
                    VerificationMode::FormalOrSymbolic => r.worker_id == "verifier_math_domain",
                    _ => false,
                };
            (authorized && r.run_id == state.run_id && r.receipt_id == *id).then_some(id.as_str())
        })
        .collect();
    let in_round = |id: &str| inputs.receipts.contains_key(id) || verifier_receipts.contains(id);
    // Applying even a failed verdict publishes its evidence. Never allow it to
    // replace the specialist's cited item or an older record in the ledger.
    let mut new_ids = HashSet::new();
    result.evidence.retain(|ev| {
        if inputs.evidence.get(ev.evidence_id.as_str()).copied() == Some(ev) {
            return false;
        }
        if ev.evidence_id.trim().is_empty()
            || state.evidence.contains_key(&ev.evidence_id)
            || !new_ids.insert(ev.evidence_id.clone())
        {
            issues.push("核验者须为新增证据提供非空且未使用的编号。".into());
            return false;
        }
        true
    });
    let submitted: BTreeMap<_, _> = result
        .evidence
        .iter()
        .map(|ev| (ev.evidence_id.as_str(), ev))
        .collect();
    for ev in result
        .evidence
        .iter()
        .chain(inputs.evidence.values().copied())
    {
        if let Some(id) = evidence_receipt_id(ev) {
            // The dispatch that submitted the specialist report precedes the
            // verifier. It cannot legitimately refer to verifier-only receipts.
            let specialist = inputs.evidence.contains_key(ev.evidence_id.as_str());
            if !in_round(id) || (specialist && !inputs.receipts.contains_key(id)) {
                issues.push(format!("证据 {} 的回执 {id} 不属于本轮。", ev.evidence_id));
            }
        }
    }

    for patch in &mut result.state_patches {
        let StatePatch::SubmitVerificationVerdict { verdict } = patch else {
            continue;
        };
        let failures = &mut verdict.blocking_issues;
        failures.extend(issues.iter().cloned());
        for id in &verdict.receipt_ids {
            if !in_round(id) {
                failures.push(format!("核验引用的回执 {id} 不属于本轮。"));
            }
        }
        // A reviewer may cite only the evidence ID. Publish its authenticated
        // underlying receipt as well so synthesis has one unambiguous allowlist.
        // Do not add incidental reads or use inferred IDs to satisfy build checks.
        let mut linked_receipts = Vec::new();
        let mut seen: HashSet<_> = verdict.receipt_ids.iter().map(String::as_str).collect();
        for id in &verdict.evidence_ids {
            if let Some(item) = submitted
                .get(id.as_str())
                .or_else(|| inputs.evidence.get(id.as_str()))
            {
                if let Some(rid) = evidence_receipt_id(item)
                    && in_round(rid)
                    && seen.insert(rid)
                {
                    linked_receipts.push(rid.to_owned());
                }
            } else {
                failures.push(format!("核验引用的证据 {id} 不属于本轮。"));
            }
        }
        let current_workspace = state.active_route().is_some_and(|route| {
            verdict.route_id == state.active_route_id
                && !verdict.verified_workspace_fingerprint.trim().is_empty()
                && route.latest_workspace_fingerprint == verdict.verified_workspace_fingerprint
                && verdict.workspace_remained_clean
        });
        if !current_workspace {
            failures.push("核验结果与当前工作区不一致，请重新核验。".into());
        }
        match state.goal.verification_mode {
            VerificationMode::CodeAndTests | VerificationMode::Hybrid => {
                if !has_passing_check(state, verdict, &verifier_receipts)
                    && !verdict
                        .blocking_issues
                        .iter()
                        .any(|issue| issue == CHECK_REQUIRED)
                {
                    verdict.blocking_issues.push(CHECK_REQUIRED.into());
                }
            }
            VerificationMode::CitationAndEvidence => {
                // The citation verifier checked the actual on-disk lines or raw
                // artifacts. A coverage reviewer cannot substitute its own IDs.
                let has_source = verdict.evidence_ids.iter().any(|id| {
                    inputs.evidence.get(id.as_str()).is_some_and(|ev| {
                        matches!(
                            ev.kind,
                            EvidenceKind::FileLineCitation { .. }
                                | EvidenceKind::WebCitation { .. }
                                | EvidenceKind::VisualObservation { .. }
                        )
                    })
                }) || verdict.receipt_ids.iter().any(|id| {
                    reports
                        .first()
                        .is_some_and(|report| report.receipt_ids.contains(id))
                        && inputs
                            .receipts
                            .get(id.as_str())
                            .is_some_and(|r| is_content_read(r))
                });
                if !has_source && failures.is_empty() {
                    failures.push("请在专员报告中引用本轮读取的文件、网页正文或界面快照。".into());
                }
            }
            VerificationMode::FormalOrSymbolic | VerificationMode::NoneRequired => {}
        }
        if verdict.passed
            && (state.goal.verification_mode == VerificationMode::FormalOrSymbolic
                || (state.goal.task_kind == TaskKind::MathProof
                    && state.goal.verification_mode == VerificationMode::Hybrid))
            && !verified_math(state, verdict, &submitted, &verifier_receipts)
        {
            verdict.blocking_issues.push("缺少本轮独立数学核验。请提交命题与分步推导，或引用同一命题的成功机器核验回执。数值抽样不足以证明结论。".into());
        }
        verdict.receipt_ids.extend(linked_receipts);
        if !verdict.missing_criteria.is_empty() {
            verdict.blocking_issues.push(format!(
                "仍需核对验收条件 {}",
                verdict.missing_criteria.join("、")
            ));
        }
        if !verdict.blocking_issues.is_empty() {
            if verdict.passed || verdict.summary.trim().is_empty() {
                verdict.summary = verdict.blocking_issues.join(" ");
            }
            verdict.passed = false;
            verdict.score_bps = 0;
        }
    }
}

fn evidence_receipt_id(item: &EvidenceItem) -> Option<&str> {
    match &item.kind {
        EvidenceKind::CommandReceipt { receipt_id, .. }
        | EvidenceKind::PatchDiffReceipt { receipt_id, .. } => Some(receipt_id),
        _ => item.receipt_id.as_deref(),
    }
}

/// A model can provide its own reconstruction of a derivation. This checks
/// that the review contains distinct steps, not mathematical correctness.
/// Only host-issued successful receipts may attest to a machine proof.
fn verified_math(
    state: &SharedState,
    verdict: &VerificationVerdict,
    submitted: &BTreeMap<&str, &EvidenceItem>,
    verifier_receipts: &HashSet<&str>,
) -> bool {
    let mut proved = false;
    for id in &verdict.evidence_ids {
        let Some(item) = submitted.get(id.as_str()) else {
            continue;
        };
        let EvidenceKind::MathVerification {
            level: MathProofLevel::FormalProof | MathProofLevel::SymbolicIdentity,
            tool,
            statement,
            artifact_id,
        } = &item.kind
        else {
            continue;
        };
        if !statement.chars().any(char::is_alphanumeric) || tool.trim().is_empty() {
            return false;
        }
        if tool == "independent_derivation" {
            if item.receipt_id.is_some()
                || artifact_id.is_some()
                || !has_derivation_steps(statement, &item.summary)
            {
                return false;
            }
        } else {
            let Some(receipt) = item
                .receipt_id
                .as_deref()
                .filter(|rid| verifier_receipts.contains(rid))
                .and_then(|rid| state.runtime_receipts.get(rid))
            else {
                return false;
            };
            if receipt.worker_id != "verifier_math_domain"
                || receipt.tool_name.strip_prefix("math_verifier:") != Some(tool.as_str())
                || receipt.command.as_deref() != Some(statement.as_str())
                || receipt.raw_output_artifact_id.as_ref() != artifact_id.as_ref()
                || !receipt.success
                || receipt.exit_code != Some(0)
                || receipt.workspace_remained_clean != Some(true)
                || receipt.workspace_fingerprint_after.as_ref()
                    != Some(&verdict.verified_workspace_fingerprint)
            {
                return false;
            }
        }
        proved = true;
    }
    proved
}

fn has_derivation_steps(statement: &str, summary: &str) -> bool {
    // Full stops delimit sentences, but a decimal point does not. Ignore
    // list numbering, numeric samples and a verbatim repeat of the claim.
    let claim = statement.trim().trim_end_matches(['.', '。']);
    let mut start = 0;
    let mut first = None;
    for (position, separator) in summary.char_indices().chain([(summary.len(), '\0')]) {
        let end = position + separator.len_utf8();
        match separator {
            '.' if summary
                .get(end..)
                .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit())) =>
            {
                continue;
            }
            '\n' | '。' | '.' | '；' | ';' | '\0' => {}
            _ => continue,
        }
        let step = summary[start..position].trim();
        start = end;
        if step == claim || !step.chars().any(char::is_alphabetic) {
            continue;
        }
        if first.is_some_and(|previous| previous != step) {
            return true;
        }
        first = Some(step);
    }
    false
}

fn has_passing_check(
    state: &SharedState,
    verdict: &VerificationVerdict,
    verifier_receipts: &HashSet<&str>,
) -> bool {
    verdict.receipt_ids.iter().any(|id| {
        verifier_receipts.contains(id.as_str())
            && state
                .runtime_receipts
                .get(id)
                .is_some_and(|r| successful_check(r, &verdict.verified_workspace_fingerprint))
    })
}

pub(super) const CHECK_REQUIRED: &str = "缺少本轮改动后的成功构建或测试回执。核验者须在受控终端运行适用的 cargo check、cargo test、pytest、npm test 或 go test 等命令，并在 receipt_ids 中引用成功回执。";

pub(super) fn successful_check(r: &ExecutionReceipt, fingerprint: &str) -> bool {
    matches!(r.tool_name.as_str(), "shell_command" | "exec_command")
        && r.success
        && r.exit_code == Some(0)
        && r.workspace_remained_clean == Some(true)
        && r.workspace_fingerprint_after.as_deref() == Some(fingerprint)
        && r.command
            .as_deref()
            .is_some_and(VerificationShellPolicy::counts_as_build_or_test)
}

pub(super) fn is_content_read(r: &ExecutionReceipt) -> bool {
    r.success
        && matches!(
            r.tool_name.as_str(),
            "read_file"
                | "web_fetch"
                | "browser_dom_snapshot"
                | "desktop_ui_tree"
                | "browser_screenshot"
                | "desktop_screenshot"
        )
}

/// Read through the last cited line once and reuse one line buffer. Preserve
/// the excerpt hash convention of str::lines().join("\n") for CRLF files.
pub(super) fn verify_excerpt(
    path: &Path,
    start: usize,
    end: usize,
    expected: &str,
) -> Result<String, &'static str> {
    if start == 0 || end < start {
        return Err("引用的行号范围无效。");
    }
    let mut reader = BufReader::new(std::fs::File::open(path).map_err(|_| "文件无法打开。")?);
    let mut buf = String::new();
    let mut has_content = false;
    let mut digest = Sha256Hasher::new();
    for index in 1..=end {
        buf.clear();
        const MAX_LINE_BYTES: u64 = 8 * 1024 * 1024;
        if reader
            .by_ref()
            .take(MAX_LINE_BYTES + 1)
            .read_line(&mut buf)
            .map_err(|_| "文件无法按 UTF-8 读取。")?
            == 0
        {
            return Err("引用的行号超过文件长度。");
        }
        if buf.len() as u64 > MAX_LINE_BYTES {
            return Err("文件包含过长的单行，请引用较小的文本文件。");
        }
        if index < start {
            continue;
        }
        let line = buf
            .strip_suffix("\r\n")
            .or_else(|| buf.strip_suffix('\n'))
            .unwrap_or(&buf);
        has_content |= !line.trim().is_empty();
        if index > start {
            digest.update(b"\n");
        }
        digest.update(line.as_bytes());
    }
    if !has_content {
        return Err("引用的内容为空。");
    }
    let digest = digest.finalize_hex();
    if !expected.is_empty() && digest != expected {
        return Err("引用的内容摘要不匹配。");
    }
    Ok(digest)
}

#[derive(serde::Deserialize)]
struct RawSource {
    call_id: String,
    tool_name: String,
    metadata: serde_json::Value,
    raw_content: String,
}

struct Source {
    // DOM controls without readable page text can be inspected, but do not
    // provide a stable key for the progress counter.
    digest: Option<String>,
    location: Option<String>,
}

/// Verify the raw output once for all references to one receipt. Each
/// citation is bound to the original tool fields, never to a display excerpt.
fn inspect_source(
    r: &ExecutionReceipt,
    store: Option<&ArtifactStore>,
    citations: &[&EvidenceItem],
    workspace_root: Option<&Path>,
) -> Result<Source, &'static str> {
    if !is_content_read(r) {
        return Err("请读取来源正文或截取界面。");
    }
    let store = store.ok_or("未打开证据存储。")?;
    let id = r
        .raw_output_artifact_id
        .as_deref()
        .ok_or("缺少原始输出。")?;
    // Bound both the initial allocation and the read if the file grows while
    // open. Web fetch allows up to 8 MiB before JSON escaping.
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    let path = store.blob_path(id).map_err(|_| "找不到原始输出。")?;
    let file = std::fs::File::open(path).map_err(|_| "无法打开原始输出。")?;
    let size = file.metadata().map_err(|_| "无法获取原始输出长度。")?.len();
    if size > MAX_BYTES {
        return Err("原始输出过大，请缩小读取范围。");
    }
    let mut blob = Vec::with_capacity(size as usize + 1);
    file.take(size + 1)
        .read_to_end(&mut blob)
        .map_err(|_| "无法读取原始输出。")?;
    if blob.len() as u64 != size {
        return Err("读取期间原始输出发生了改变。");
    }
    if id.strip_prefix("art_") != Some(&sha256_hex(&blob)[..16]) {
        return Err("原始输出摘要不匹配。");
    }
    let raw: RawSource = serde_json::from_slice(&blob).map_err(|_| "原始输出格式错误。")?;
    drop(blob);
    if raw.call_id != r.call_id || raw.tool_name != r.tool_name {
        return Err("原始输出与工具回执不匹配。");
    }
    let text = raw.raw_content.as_str();
    let meta = &raw.metadata;
    let field = |name: &str| meta.get(name).and_then(serde_json::Value::as_str);
    let mut rendered_hash = None;
    for item in citations {
        match &item.kind {
            EvidenceKind::FileLineCitation { .. } if r.tool_name == "read_file" => {}
            EvidenceKind::WebCitation {
                url,
                content_sha256,
                artifact_id,
                ..
            } => {
                if !matches!(r.tool_name.as_str(), "web_fetch" | "browser_dom_snapshot")
                    || ![field("url"), field("final_url")].contains(&Some(url.trim()))
                {
                    return Err("网址与读取回执不匹配。");
                }
                if !content_sha256.is_empty()
                    && field("content_sha256") != Some(content_sha256)
                    && rendered_hash.get_or_insert_with(|| sha256_hex(text.as_bytes()))
                        != content_sha256
                {
                    return Err("网页正文摘要不匹配。");
                }
                if let Some(artifact) = artifact_id
                    && artifact != id
                    && field("fetched_artifact_id") != Some(artifact)
                {
                    return Err("网页存档与读取回执不匹配。");
                }
            }
            EvidenceKind::VisualObservation { artifact_id, .. } => {
                if !matches!(
                    r.tool_name.as_str(),
                    "browser_screenshot" | "desktop_screenshot" | "desktop_ui_tree"
                ) || (field("artifact_id") != Some(artifact_id) && artifact_id != id)
                {
                    return Err("界面存档与读取回执不匹配。");
                }
            }
            _ => return Err("引用类型不匹配。"),
        }
    }
    let empty = "来源内容为空或损坏。";
    let mut location = None;
    let digest = match r.tool_name.as_str() {
        "read_file" => {
            let (hash, path, start, end) = file_content(text).ok_or(empty)?;
            let resolved =
                workspace_root.map(|root| openo1_apply_patch::resolve_target_path(root, path));
            if let (Some(root), Some(resolved)) = (workspace_root, resolved.as_ref()) {
                for citation in citations {
                    if let EvidenceKind::FileLineCitation {
                        path: cited,
                        start_line,
                        end_line,
                        ..
                    } = &citation.kind
                        && (*start_line < start
                            || *end_line > end
                            || *resolved != openo1_apply_patch::resolve_target_path(root, cited))
                    {
                        return Err("文件路径或行号与读取回执不一致。");
                    }
                }
            }
            let visible = resolved
                .as_ref()
                .zip(workspace_root)
                .and_then(|(file, root)| file.strip_prefix(root).ok())
                .unwrap_or(path);
            location = Some(file_location(visible, start, end));
            Some(hash)
        }
        "web_fetch" => {
            let (_, body) = text.split_once("\n\n").ok_or(empty)?;
            if body.trim().is_empty() {
                return Err(empty);
            }
            // Extracted text excludes the transport headers and hidden page
            // markup. Keep its digest distinct from the HTTP body checksum.
            Some(sha256_hex(body.trim().as_bytes()))
        }
        "browser_dom_snapshot" => {
            let page = text
                .split_once("\nPage Text:\n")
                .map(|(_, body)| body.trim())
                .filter(|body| !body.is_empty());
            if page.is_none() && !meta["element_count"].as_u64().is_some_and(|n| n > 0) {
                return Err(empty);
            }
            page.map(|body| sha256_hex(body.as_bytes()))
        }
        "desktop_ui_tree" => {
            let nodes = meta["nodes"]
                .as_array()
                .filter(|n| !n.is_empty())
                .ok_or(empty)?;
            // Hash only labelled controls and their semantics. Window handles,
            // generated automation IDs, positions and input values are volatile.
            let mut hash = Sha256Hasher::new();
            let mut labelled = false;
            for node in nodes {
                let Some(name) = node["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                labelled = true;
                for part in [node["control_type"].as_str().unwrap_or_default(), name] {
                    hash.update(&(part.len() as u64).to_be_bytes());
                    hash.update(part.as_bytes());
                }
                hash.update(&[u8::from(node["enabled"].as_bool().unwrap_or(true))]);
            }
            labelled.then(|| hash.finalize_hex())
        }
        "browser_screenshot" | "desktop_screenshot" => {
            let image = field("artifact_id").ok_or("缺少截图。")?;
            let digest = field("sha256").ok_or("截图缺少内容摘要。")?;
            // Daemon screenshots live in a separate global, content-addressed
            // store. Authenticate the complete ID from the host tool envelope.
            // The local engine uses shorter IDs, so verify the underlying blob.
            if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("截图内容摘要格式错误。");
            }
            if image.strip_prefix("art_") != Some(digest) {
                let path = store.blob_path(image).map_err(|_| "找不到截图。")?;
                let hash = sha256_file_streaming(&path).map_err(|_| "截图读取失败。")?;
                if digest != hash || image.strip_prefix("art_") != Some(&hash[..16]) {
                    return Err("截图内容摘要不匹配。");
                }
            }
            Some(digest.to_ascii_lowercase())
        }
        _ => return Err(empty),
    };
    Ok(Source { digest, location })
}

/// Match the read_file rendering and the excerpt verifier's newline
/// convention. A file alias, line number or a change to unrelated lines
/// outside the selected range cannot generate a new progress key.
fn file_content(text: &str) -> Option<(String, &Path, usize, usize)> {
    let mut lines = text.lines();
    let (path, range) = lines
        .next()?
        .strip_prefix("File: ")?
        .rsplit_once(" (lines ")?;
    let (range, total) = range.strip_suffix(')')?.split_once(" of ")?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<usize>().ok()?;
    let end = end.parse::<usize>().ok()?;
    if start == 0 || start > end || end > total.parse::<usize>().ok()? {
        return None;
    }
    let mut hash = Sha256Hasher::new();
    let mut nonempty = false;
    for index in start..=end {
        let (number, line) = lines.next()?.strip_prefix('L')?.split_once(": ")?;
        if number.parse::<usize>().ok()? != index {
            return None;
        }
        nonempty |= !line.trim().is_empty();
        if index > start {
            hash.update(b"\n");
        }
        hash.update(line.as_bytes());
    }
    if !nonempty || lines.next().is_some() {
        return None;
    }
    Some((hash.finalize_hex(), Path::new(path), start, end))
}

fn file_location(path: &Path, start: usize, end: usize) -> String {
    let visible = path.to_str().filter(|p| {
        !p.is_empty()
            && p.len() <= 160
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            && p.chars()
                .all(|c| c.is_alphanumeric() || "/\\._- ".contains(c))
            && !p.split(['/', '\\']).any(|part| {
                let part = part.to_ascii_lowercase();
                part == ".."
                    || part.starts_with('.') && part != "."
                    || ["token", "secret", "password", "credential", ".pem", ".key"]
                        .iter()
                        .any(|s| part.contains(s))
            })
    });
    format!("{} L{start}-L{end}", visible.unwrap_or("[path omitted]"))
}

/// The reviewer gets only this dispatch's source locators. Do not forward
/// model-supplied descriptions, command lines, page URLs, UI text or source
/// contents. A locator alone does not establish a factual claim.
#[derive(Default)]
pub(super) struct EvidenceBrief<'a> {
    checked: HashSet<&'a str>,
    text: String,
    entries: usize,
    keys: Vec<String>,
}

const MAX_SOURCES: usize = 16;
const MAX_BYTES: usize = 3072;

impl<'a> EvidenceBrief<'a> {
    pub(super) fn checked(&self, id: &str) -> bool {
        self.checked.contains(id)
    }

    pub(super) fn file(&mut self, path: &Path, start: usize, end: usize, digest: String) {
        self.add(
            format!("file {}", file_location(path, start, end)),
            Some(digest),
        );
    }

    fn add(&mut self, mut entry: String, digest: Option<String>) {
        if let Some(hash) = digest {
            entry.push_str(" content sha256 prefix=");
            entry.push_str(&hash[..16]);
            // Keep a bounded, deterministic subset. Random receipt IDs and
            // reordered citations must not change it on long reports.
            if let Err(index) = self.keys.binary_search(&hash)
                && index < MAX_SOURCES
            {
                if self.keys.len() == MAX_SOURCES {
                    self.keys.pop();
                }
                self.keys.insert(index, hash);
            }
        }
        if self.text.is_empty() {
            self.text.push_str(
                "\nCurrent source index. Independently check each claim against its source.",
            );
        }
        if self.entries < MAX_SOURCES && self.text.len() + 3 + entry.len() <= MAX_BYTES {
            self.text.push_str("\n- ");
            self.text.push_str(&entry);
            self.entries += 1;
        }
    }

    /// Group all explicit references, including inline evidence, before
    /// opening an artifact. Never scan uncited tools or the historical ledger.
    pub(super) fn collect(
        &mut self,
        report: &'a WorkerReport,
        inputs: &CitationInputs<'a>,
        artifacts: Option<&ArtifactStore>,
        workspace_root: Option<&Path>,
        issues: &mut Vec<String>,
    ) -> Vec<String> {
        let mut references = BTreeMap::<&str, Vec<&EvidenceItem>>::new();
        for id in &report.receipt_ids {
            if inputs
                .receipts
                .get(id.as_str())
                .is_some_and(|r| is_content_read(r))
            {
                references.entry(id).or_default();
            }
        }
        for ev in inputs.evidence.values() {
            if matches!(
                ev.kind,
                EvidenceKind::WebCitation { .. }
                    | EvidenceKind::VisualObservation { .. }
                    | EvidenceKind::FileLineCitation { .. }
            ) && let Some(id) = ev.receipt_id.as_deref()
            {
                references.entry(id).or_default().push(ev);
            }
        }
        let mut ids = Vec::new();
        for (id, citations) in references {
            let Some(r) = inputs.receipts.get(id) else {
                issues.push("引用缺少本轮读取回执。".into());
                continue;
            };
            match inspect_source(r, artifacts, &citations, workspace_root) {
                Err(reason) => issues.push(format!("回执 {id} 无法复核，{reason}")),
                Ok(source) => {
                    self.checked.insert(id);
                    ids.push(id.to_owned());
                    if id.len() > 80
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    {
                        continue;
                    }
                    let mut entry = format!("{} {id}", r.tool_name);
                    if let Some(location) = source.location {
                        entry.push(' ');
                        entry.push_str(&location);
                    }
                    self.add(entry, source.digest);
                }
            }
        }
        ids
    }

    pub(super) fn finish(self) -> (String, Vec<String>) {
        (self.text, self.keys)
    }
}

/// For non-investigation tasks only. Investigation produces both values
/// while checking the citations and the cited workspace lines on disk.
pub(crate) fn boost_evidence_brief(
    state: &SharedState,
    artifacts: Option<&ArtifactStore>,
) -> (String, Vec<String>) {
    let Some(report) = state.specialist_report().filter(|_| state.is_boost()) else {
        return Default::default();
    };
    let mut issues = Vec::new();
    let inputs = CitationInputs::for_reports(state, &state.active_route_id, &[report], &mut issues);
    if !issues.is_empty() {
        return (
            "\nCurrent source references failed provenance checks.".into(),
            Vec::new(),
        );
    }
    let mut brief = EvidenceBrief::default();
    brief.collect(report, &inputs, artifacts, None, &mut issues);
    brief.finish()
}
