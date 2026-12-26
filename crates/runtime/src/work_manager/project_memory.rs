//! Standard has no personal-memory handle. It gets a bounded first *page*
//! and can read any active entry in this project to the end, even on resume.
use std::fmt::Write;

use async_trait::async_trait;
use openo1_protocol::take_bytes_at_char_boundary;
use openo1_storage::repo::projects::recall::{ProjectMemoryChunk, ProjectMemoryLookup};
use openo1_storage::{Project, ProjectsRepo};
use openo1_tools::{
    ApprovalRequirement, ConcurrencyDomain, FunctionToolSpec, MutationDomain, ToolError,
    ToolHandler, ToolInvocation, ToolPayload, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;

use crate::error::RuntimeResult;

pub(super) struct ProjectMemoryRecall {
    pub repo: ProjectsRepo,
    pub project_id: String,
}

pub(super) async fn initial_context(
    repo: &ProjectsRepo,
    project: &Project,
    prompt: &str,
) -> RuntimeResult<Option<String>> {
    // Only a search hint is sampled. The original user prompt stays intact.
    // Do not construct an FTS expression the size of an attached document.
    let query = take_bytes_at_char_boundary(prompt, 512);
    let page = repo.project_memory_page(
        &project.id,
        ProjectMemoryLookup::Context(query.to_owned()),
        0, 33, 2048,
    ).await?;
    if page.is_empty() {
        return Ok(None);
    }
    let mut body = format!(
        "## Project Memory (Isolated to project '{}')\nUse project_memory_recall to list or search all current entries. For a partial entry use its id and start_byte=next_byte.\n",
        take_bytes_at_char_boundary(&project.name, 256),
    );
    let shown = append_entries(&mut body, &page, 32, 24 * 1024);
    // Context is ranked for this prompt. An unfiltered listing has its own
    // stable order, so do not reuse a context page offset as a listing offset.
    if page.len() > shown {
        body.push_str("More entries available via project_memory_recall({}).\n");
    }
    Ok(Some(body))
}

fn append_entries(
    text: &mut String,
    page: &[ProjectMemoryChunk],
    count: usize,
    budget: usize,
) -> usize {
    let mut shown = 0;
    for item in page.iter().take(count) {
        let start = text.len();
        let _ = write!(text, "- [id={} | {}{}] {}: {}", item.id, item.category,
            if item.locked { " | locked" } else { "" }, item.title, item.content);
        if let Some(next) = item.next_byte {
            let _ = write!(text, " [partial, next_byte={next}]");
        }
        text.push('\n');
        if text.len() > budget {
            text.truncate(start);
            break;
        }
        shown += 1;
    }
    shown
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    id: Option<String>,
    query: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    start_byte: usize,
    limit: Option<usize>,
}

#[async_trait]
impl ToolHandler for ProjectMemoryRecall {
    fn archive_output(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "project_memory_recall"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().into(),
            description: "Read only the current project's active memories. Call with {} to list, query to search, or id to read one. Follow next_offset with the same query, and next_byte with id and start_byte until complete.".into(),
            parameters: json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "id":{"type":"string","description":"Project memory ID from this project."},
                    "query":{"type":"string","description":"Search keywords."},
                    "offset":{"type":"integer","minimum":0,"description":"Next result offset for listing or searching."},
                    "start_byte":{"type":"integer","minimum":0,"description":"Use next_byte with a single id."},
                    "limit":{"type":"integer","minimum":1,"description":"Requested page size."}
                }
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool { false }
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
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return Err(ToolError::RespondToModel("Expected JSON arguments.".into()));
        };
        let args: Args = serde_json::from_str(arguments)
            .map_err(|e| ToolError::RespondToModel(format!("Invalid project_memory_recall arguments: {e}")))?;
        let single = args.id.is_some();
        if (single && (args.offset != 0 || args.query.is_some())) || (!single && args.start_byte != 0) {
            return Err(ToolError::RespondToModel("Use id + start_byte for a single entry, or query + offset for a search.".into()));
        }
        let lookup = if let Some(id) = args.id {
            ProjectMemoryLookup::Read { id, start_byte: args.start_byte }
        } else if let Some(q) = args.query.filter(|q| !q.trim().is_empty()) {
            ProjectMemoryLookup::Search(q)
        } else {
            ProjectMemoryLookup::List
        };
        let budget = invocation.context.truncation_policy.byte_budget().saturating_sub(128);
        let count = if single { 1 } else { args.limit.unwrap_or(10).clamp(1, 32) };
        let bytes = (budget / count).saturating_sub(640).max(512);
        let page = self.repo.project_memory_page(
            &self.project_id, lookup, args.offset, count + 1, bytes
        ).await.map_err(|e| ToolError::RespondToModel(format!("Project memory read failed: {e}")))?;
        if page.is_empty() {
            return Ok(ToolResult::ok("No matching active memories in this project."));
        }
        let mut output = String::new();
        let shown = append_entries(&mut output, &page, count, budget);
        if shown == 0 {
            return Err(ToolError::RespondToModel("Output window too small for a memory entry.".into()));
        }
        if shown < page.len() {
            let _ = writeln!(output, "next_offset={}", args.offset.saturating_add(shown));
        }
        Ok(ToolResult::ok_with_metadata(output, json!({"hits_count":shown})))
    }
}
