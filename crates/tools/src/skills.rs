//! Hot-reloadable, symlink-safe `SkillRegistry` and read-only `list_skills` / `read_skill` tools.
//!
//! Scans trusted skill roots (e.g. `~/.openo1/skills` and `<workspace>/.openo1/skills`),
//! parses `SKILL.md` frontmatter without external YAML dependencies, swaps snapshots atomically,
//! and preserves deterministic `(scope, name ASC)` ordering for Prefix-Cache stability.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use openo1_protocol::BlockerSource;
use openo1_protocol::take_bytes_at_char_boundary;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::context::{ToolError, ToolInvocation};
use crate::locks::{ConcurrencyDomain, MutationDomain};
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::{FunctionToolSpec, ToolPayload, ToolResult, ToolSpec};

const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
const MAX_SKILL_DESC_BYTES: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    User,
    Workspace,
}

impl SkillScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub scope: SkillScope,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub scope: SkillScope,
    pub dir: PathBuf,
    pub skill_md: PathBuf,
}

fn display_skill_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
}

impl SkillEntry {
    pub fn summary(&self) -> SkillSummary {
        SkillSummary {
            name: self.name.clone(),
            description: self.description.clone(),
            scope: self.scope,
            path: display_skill_path(&self.skill_md),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RootFingerprintEntry {
    scope: SkillScope,
    dir_name: String,
    md_len: u64,
    md_mtime_nanos: u128,
}

#[derive(Debug, Default)]
struct SkillSnapshot {
    fingerprint: Vec<RootFingerprintEntry>,
    /// Deterministic order: `(scope, name ASC)` — workspace overrides user with same name in lookup.
    /// Last valid snapshot keyed by `(scope, dir_name)` so corrupt live edits preserve the prior
    /// entry even when frontmatter `name` differs from its containing directory name.
    by_dir: BTreeMap<(SkillScope, String), SkillEntry>,
    index_by_name: BTreeMap<String, SkillEntry>,
    rendered_index: String,
}

#[derive(Debug, Clone)]
pub struct SkillRoot {
    pub scope: SkillScope,
    pub path: PathBuf,
}

/// Thread-safe, atomically swapped skill registry with lightweight fingerprint-gated hot-reload.
#[derive(Clone)]
pub struct SkillRegistry {
    roots: Vec<SkillRoot>,
    snapshot: Arc<RwLock<Arc<SkillSnapshot>>>,
}

impl SkillRegistry {
    pub fn new(roots: Vec<SkillRoot>) -> Self {
        let reg = Self {
            roots,
            snapshot: Arc::new(RwLock::new(Arc::new(SkillSnapshot::default()))),
        };
        let _ = reg.refresh_if_changed();
        reg
    }

    /// Builds default trusted roots: `~/.openo1/skills` and optional `<workspace_root>/.openo1/skills`.
    pub fn for_workspace(workspace_root: Option<&Path>) -> Self {
        let mut roots = Vec::with_capacity(2);
        if let Some(home) = user_home_dir() {
            roots.push(SkillRoot {
                scope: SkillScope::User,
                path: home.join(".openo1").join("skills"),
            });
        }
        if let Some(ws) = workspace_root {
            roots.push(SkillRoot {
                scope: SkillScope::Workspace,
                path: ws.join(".openo1").join("skills"),
            });
        }
        Self::new(roots)
    }

    /// Refreshes the in-memory snapshot atomically only when a skill root's directory
    /// fingerprint changed. Malformed updated entries preserve their last valid snapshot entry.
    pub fn refresh_if_changed(&self) -> bool {
        let fp = compute_fingerprint(&self.roots);
        {
            let cur = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
            if cur.fingerprint == fp {
                return false;
            }
        }
        let prev = Arc::clone(&self.snapshot.read().unwrap_or_else(PoisonError::into_inner));
        let (new_entries, new_by_dir) = scan_roots(&self.roots, &prev.by_dir);
        let mut index_by_name = BTreeMap::new();
        for entry in new_entries.values() {
            // BTreeMap iterates User first, then Workspace, so Workspace naturally overrides User.
            index_by_name.insert(entry.name.clone(), entry.clone());
        }
        let rendered_index = render_index_block(index_by_name.values());
        let next = Arc::new(SkillSnapshot {
            fingerprint: fp,
            by_dir: new_by_dir,
            index_by_name,
            rendered_index,
        });
        *self.snapshot.write().unwrap_or_else(PoisonError::into_inner) = next;
        true
    }

    pub fn summaries(&self) -> Vec<SkillSummary> {
        let _ = self.refresh_if_changed();
        let snap = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        snap.index_by_name.values().map(SkillEntry::summary).collect()
    }

    pub fn lookup(&self, name: &str) -> Option<SkillEntry> {
        let _ = self.refresh_if_changed();
        let snap = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        snap.index_by_name.get(name.trim()).cloned()
    }

    /// Deterministic compact Markdown block suitable for system prompt injection without
    /// breaking Prefix Cache when the skill set is unchanged.
    pub fn render_index(&self) -> String {
        let _ = self.refresh_if_changed();
        let snap = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        snap.rendered_index.clone()
    }

    /// Safely reads `SKILL.md` (or a normalized relative asset inside the skill directory),
    /// rejecting absolute paths, parent traversal, and symlinks.
    pub fn read_skill_file(
        &self,
        name: &str,
        relative_path: Option<&str>,
    ) -> Result<(SkillSummary, String, String), ToolError> {
        let trimmed = name.trim();
        let Some(entry) = self.lookup(trimmed) else {
            return Err(ToolError::blocked(
                BlockerSource::TechnicalFailure,
                format!("skill '{trimmed}' not found in trusted skill roots; call list_skills to inspect available skills"),
            ));
        };
        let canonical_dir = fs::canonicalize(&entry.dir).map_err(|e| {
            ToolError::blocked(
                BlockerSource::TechnicalFailure,
                format!("skill directory unavailable for '{trimmed}': {e}"),
            )
        })?;
        let rel = match relative_path.map(str::trim).filter(|s| !s.is_empty()) {
            None => PathBuf::from("SKILL.md"),
            Some(raw) => validate_relative_skill_path(raw)?,
        };
        // Reject symlinks on every intermediate directory as well as the leaf file.
        let mut cursor = canonical_dir.clone();
        for comp in rel.components() {
            cursor.push(comp);
            let meta = fs::symlink_metadata(&cursor).map_err(|e| {
                ToolError::blocked(
                    BlockerSource::TechnicalFailure,
                    format!("skill file '{}' not readable: {e}", rel.display()),
                )
            })?;
            if meta.file_type().is_symlink() {
                return Err(ToolError::blocked(
                    BlockerSource::PermissionPolicy,
                    format!("refusing to follow symlink inside skill '{trimmed}': {}", rel.display()),
                ));
            }
        }
        let candidate = cursor;
        let sym_meta = fs::symlink_metadata(&candidate).map_err(|e| {
            ToolError::blocked(
                BlockerSource::TechnicalFailure,
                format!("skill file '{}' not readable: {e}", rel.display()),
            )
        })?;
        if !sym_meta.is_file() {
            return Err(ToolError::RespondToModel(format!(
                "skill path '{}' is not a regular file",
                rel.display()
            )));
        }
        let canonical_target = fs::canonicalize(&candidate).map_err(|e| {
            ToolError::blocked(
                BlockerSource::TechnicalFailure,
                format!("failed resolving skill file '{}': {e}", rel.display()),
            )
        })?;
        if !canonical_target.starts_with(&canonical_dir) {
            return Err(ToolError::blocked(
                BlockerSource::PermissionPolicy,
                format!("skill path '{}' escapes skill root directory", rel.display()),
            ));
        }
        if sym_meta.len() > MAX_SKILL_FILE_BYTES {
            return Err(ToolError::RespondToModel(format!(
                "skill file '{}' exceeds {MAX_SKILL_FILE_BYTES} byte limit ({} bytes)",
                rel.display(),
                sym_meta.len()
            )));
        }
        let content = fs::read_to_string(&canonical_target).map_err(|e| {
            ToolError::blocked(
                BlockerSource::TechnicalFailure,
                format!("failed reading UTF-8 skill file '{}': {e}", rel.display()),
            )
        })?;
        Ok((
            entry.summary(),
            rel.to_string_lossy().replace('\\', "/"),
            content,
        ))
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn compute_fingerprint(roots: &[SkillRoot]) -> Vec<RootFingerprintEntry> {
    let mut fp = Vec::new();
    for root in roots {
        let Ok(read_dir) = fs::read_dir(&root.path) else {
            continue;
        };
        for item in read_dir.flatten() {
            let path = item.path();
            let Ok(dir_meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            let Ok(md_meta) = fs::symlink_metadata(&skill_md) else {
                continue;
            };
            if md_meta.file_type().is_symlink() || !md_meta.is_file() {
                continue;
            }
            let mtime = md_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            fp.push(RootFingerprintEntry {
                scope: root.scope,
                dir_name: item.file_name().to_string_lossy().into_owned(),
                md_len: md_meta.len(),
                md_mtime_nanos: mtime,
            });
        }
    }
    fp.sort();
    fp
}

fn scan_roots(
    roots: &[SkillRoot],
    previous_by_dir: &BTreeMap<(SkillScope, String), SkillEntry>,
) -> (
    BTreeMap<(SkillScope, String), SkillEntry>,
    BTreeMap<(SkillScope, String), SkillEntry>,
) {
    let mut out = BTreeMap::new();
    let mut by_dir = BTreeMap::new();
    for root in roots {
        let Ok(canonical_root) = fs::canonicalize(&root.path) else {
            continue;
        };
        let Ok(read_dir) = fs::read_dir(&canonical_root) else {
            continue;
        };
        // Sort directory names so duplicate `name` collisions inside one root stay deterministic.
        let mut items: Vec<_> = read_dir.flatten().collect();
        items.sort_by_key(|entry| entry.file_name());
        for item in items {
            let dir_path = item.path();
            let Ok(dir_meta) = fs::symlink_metadata(&dir_path) else {
                continue;
            };
            if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                continue;
            }
            let Ok(canonical_dir) = fs::canonicalize(&dir_path) else {
                continue;
            };
            if !canonical_dir.starts_with(&canonical_root) {
                continue;
            }
            let dir_name = item.file_name().to_string_lossy().into_owned();
            let skill_md = canonical_dir.join("SKILL.md");
            let Ok(md_meta) = fs::symlink_metadata(&skill_md) else {
                continue;
            };
            if md_meta.file_type().is_symlink() || !md_meta.is_file() {
                continue;
            }
            let parsed = if md_meta.len() <= MAX_SKILL_FILE_BYTES {
                fs::read_to_string(&skill_md)
                    .ok()
                    .and_then(|raw| parse_skill_frontmatter(&raw))
            } else {
                None
            };
            if let Some((name, description)) = parsed {
                let entry = SkillEntry {
                    name: name.clone(),
                    description,
                    scope: root.scope,
                    dir: canonical_dir,
                    skill_md,
                };
                out.insert((root.scope, name), entry.clone());
                by_dir.insert((root.scope, dir_name), entry);
            } else if let Some(prev_entry) = previous_by_dir.get(&(root.scope, dir_name.clone())) {
                // Keep the last valid version when a live edit leaves frontmatter invalid or oversized.
                out.insert((root.scope, prev_entry.name.clone()), prev_entry.clone());
                by_dir.insert((root.scope, dir_name), prev_entry.clone());
            }
        }
    }
    (out, by_dir)
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !name.starts_with('.')
        && !name.contains("..")
}

fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    let mut last_ws = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
        if out.len() >= max_bytes {
            break;
        }
    }
    take_bytes_at_char_boundary(out.trim(), max_bytes).to_string()
}

fn strip_quotes(val: &str) -> &str {
    let t = val.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn parse_skill_frontmatter(raw: &str) -> Option<(String, String)> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut name: Option<String> = None;
    let mut desc_parts: Vec<String> = Vec::new();
    let mut reading_desc_block = false;
    let mut closed = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if reading_desc_block && !trimmed.is_empty() {
                desc_parts.push(trimmed.to_string());
            }
            continue;
        }
        reading_desc_block = false;
        if let Some(rest) = trimmed.strip_prefix("name:") {
            let candidate = sanitize_single_line(strip_quotes(rest), 80);
            if is_valid_skill_name(&candidate) {
                name = Some(candidate);
            }
        } else if let Some(rest) = trimmed.strip_prefix("description:") {
            let v = rest.trim();
            if matches!(v, ">" | "|" | ">-" | "|-") {
                desc_parts.clear();
                reading_desc_block = true;
            } else {
                desc_parts.clear();
                desc_parts.push(strip_quotes(v).to_string());
            }
        }
    }
    if !closed {
        return None;
    }
    let name = name?;
    let desc = sanitize_single_line(&desc_parts.join(" "), MAX_SKILL_DESC_BYTES);
    if desc.is_empty() {
        return None;
    }
    Some((name, desc))
}

fn validate_relative_skill_path(raw: &str) -> Result<PathBuf, ToolError> {
    if raw.contains('\0') {
        return Err(ToolError::blocked(
            BlockerSource::PermissionPolicy,
            "skill relative_path cannot contain NUL bytes",
        ));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(ToolError::blocked(
            BlockerSource::PermissionPolicy,
            "skill relative_path must be relative, not absolute",
        ));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => {
                // Reject NTFS alternate data streams (`file.md:stream`) on Windows.
                if seg.to_string_lossy().contains(':') {
                    return Err(ToolError::blocked(
                        BlockerSource::PermissionPolicy,
                        format!("skill relative_path '{}' cannot contain ':' stream syntax", raw),
                    ));
                }
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolError::blocked(
                    BlockerSource::PermissionPolicy,
                    format!("skill relative_path '{}' cannot traverse outside skill root", raw),
                ));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Ok(PathBuf::from("SKILL.md"));
    }
    Ok(out)
}

fn render_index_block<'a>(entries: impl Iterator<Item = &'a SkillEntry>) -> String {
    let mut out = String::new();
    for entry in entries {
        if out.is_empty() {
            out.push_str("## Available Skills\n");
        }
        out.push_str("- `");
        out.push_str(&entry.name);
        out.push_str("` (");
        out.push_str(entry.scope.as_str());
        out.push_str("): ");
        out.push_str(&entry.description);
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn resolve_registry(ctx: &crate::context::ToolContext) -> SkillRegistry {
    if let Some(reg) = &ctx.skill_registry {
        return reg.clone();
    }
    SkillRegistry::for_workspace(Some(&ctx.workspace_root))
}

// ---------------------------------------------------------------------------
// Tool Handlers: list_skills & read_skill
// ---------------------------------------------------------------------------

pub struct ListSkillsHandler;

#[async_trait]
impl ToolHandler for ListSkillsHandler {
    fn name(&self) -> &'static str {
        "list_skills"
    }

    fn archive_output(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().to_string(),
            description: "List installed OpenO1 skills available in trusted user (`~/.openo1/skills`) and workspace (`.openo1/skills`) directories with name, single-line description, scope, and canonical SKILL.md path.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::LocalStoreRead
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let reg = resolve_registry(&invocation.context);
        let skills = reg.summaries();
        if skills.is_empty() {
            return Ok(ToolResult::ok_with_metadata(
                "No skills currently installed in ~/.openo1/skills or workspace .openo1/skills.",
                json!({ "skills": [] }),
            ));
        }
        let mut lines = Vec::with_capacity(skills.len());
        for s in &skills {
            lines.push(format!(
                "- {} [{}]: {} ({})",
                s.name,
                s.scope.as_str(),
                s.description,
                s.path
            ));
        }
        Ok(ToolResult::ok_with_metadata(
            lines.join("\n"),
            json!({ "skills": skills }),
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSkillArgs {
    name: String,
    #[serde(default)]
    relative_path: Option<String>,
}

pub struct ReadSkillHandler;

#[async_trait]
impl ToolHandler for ReadSkillHandler {
    fn name(&self) -> &'static str {
        "read_skill"
    }

    fn archive_output(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().to_string(),
            description: "Read a skill's `SKILL.md` (or a normalized relative asset inside that skill's directory). Rejects symlinks and path traversal outside the skill directory.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Exact skill name reported by `list_skills`."
                    },
                    "relative_path": {
                        "type": "string",
                        "description": "Optional relative file path inside the skill directory (defaults to `SKILL.md`)."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::LocalStoreRead
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(ToolError::RespondToModel(
                "read_skill expects JSON function arguments".to_string(),
            ));
        };
        let args: ReadSkillArgs = serde_json::from_str(&arguments)
            .map_err(|e| ToolError::RespondToModel(format!("invalid read_skill arguments: {e}")))?;
        let reg = resolve_registry(&invocation.context);
        let (summary, rel, content) = reg.read_skill_file(&args.name, args.relative_path.as_deref())?;
        Ok(ToolResult::ok_with_metadata(
            format!(
                "# Skill `{}` ({}) — {}\n\n{}",
                summary.name,
                summary.scope.as_str(),
                rel,
                content
            ),
            json!({
                "skill": summary,
                "relative_path": rel,
            }),
        ))
    }
}
