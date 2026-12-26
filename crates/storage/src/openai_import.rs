//! Reusable streaming importer for OpenAI ChatGPT full data exports.
//!
//! Architecture highlights:
//! - **Lossless reasoning archive without violating live-only invariant**:
//!   Live `chat_nodes.reasoning_text` remains strictly `NULL` and unused.
//!   OpenAI `thoughts` and `reasoning_recap` node chains are collapsed onto the
//!   following assistant reply node (or flushed as a lightweight orphan node
//!   if interrupted) and stored as immutable SHA-256 `ArtifactStore` JSON blobs
//!   (`kind = "imported_reasoning_archive"`) referenced via
//!   `chat_nodes.metadata_json.imported_reasoning`.
//! - **Bounded memory & high throughput**:
//!   - Parallel 4-thread streaming `.dat` ingestion (64 KiB buffer per worker)
//!     with cross-file SHA-256 deduplication and `O(1)` skip of already-indexed
//!     external IDs.
//!   - Shard-by-shard parsing of `conversations-*.json` (peak RAM ~1 shard).
//!   - Batched SQLite transactions (16 conversations/tx) including FTS5 updates.
//!   - Oversized node metadata (> 16 KiB) offloaded to `ArtifactStore`
//!     (`kind = "imported_node_metadata"`) to stay well under desktop 10 MiB
//!     JSON response limits.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Instant;

use openo1_protocol::CapabilityPolicy;
use openo1_protocol::ContentItem;
use openo1_protocol::ImageDetail;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::PermissionTier;
use rusqlite::params;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::Storage;
use crate::artifacts::sniff_mime_type;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::fts::upsert_fts_document;
use crate::models::BranchRole;
use crate::models::ChatRole;
use crate::models::DreamState;
use crate::models::InlineAnnotation;
use crate::models::NodeReaction;
use crate::models::NodeVisibility;
use crate::models::RecallEntityKind;
use crate::models::WorkspaceMode;
use crate::models::execution_tier_to_str;
use crate::models::make_preview_text;
use crate::models::permission_tier_to_str;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

pub const OPENAI_SOURCE: &str = "openai_chatgpt";
const MAX_INLINE_NODE_METADATA_BYTES: usize = 16 * 1024;
const CONV_BATCH_SIZE: usize = 16;
const ARTIFACT_BATCH_SIZE: usize = 200;
const DAT_INGEST_WORKERS: usize = 4;

#[derive(Debug, Clone)]
pub struct OpenAiImportOptions {
    pub export_dir: PathBuf,
    pub dry_run: bool,
    /// Optional dir for writing a privacy-safe JSON import summary.
    pub summary_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenAiImportReport {
    pub dry_run: bool,
    pub elapsed_ms: u64,
    pub shards_scanned: usize,
    pub dat_files_found: usize,
    pub dat_files_ingested: usize,
    pub dat_files_deduplicated: usize,
    pub dat_files_skipped_existing: usize,
    pub dat_bytes_processed: u64,
    pub library_files_indexed: usize,
    pub library_files_missing_dat: usize,
    pub projects_created: usize,
    pub projects_skipped_existing: usize,
    pub conversations_total: usize,
    pub conversations_imported: usize,
    pub conversations_skipped_existing: usize,
    pub conversations_do_not_remember: usize,
    pub conversations_with_branches: usize,
    pub nodes_kept: usize,
    pub nodes_dream_pending: usize,
    pub nodes_dream_skipped: usize,
    pub fts_docs_indexed: usize,
    pub reasoning_thought_nodes_collapsed: usize,
    pub reasoning_recap_nodes_collapsed: usize,
    pub reasoning_archives_written: usize,
    pub reasoning_orphan_placeholders: usize,
    pub metadata_archives_written: usize,
    pub image_items_linked: usize,
    pub file_items_linked: usize,
    pub external_media_placeholders: usize,
    pub annotations_linked: usize,
    pub feedbacks_linked: usize,
    pub unimported_aux_files: Vec<String>,
}

#[derive(Debug, Clone)]
struct LibraryFileInfo {
    file_name: Option<String>,
    mime_type: Option<String>,
    gizmo_id: Option<String>,
    is_project: bool,
    category: Option<String>,
    artifact_type: Option<String>,
    origination_thread_id: Option<String>,
    origination_message_id: Option<String>,
    created_at: Option<String>,
}

#[derive(Debug, Clone)]
struct IngestedDat {
    artifact_id: String,
    byte_len: u64,
    mime_type: String,
    original_name: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingDatMeta {
    stem: String,
    artifact_id: String,
    sha256: String,
    byte_len: u64,
    kind: String,
    mime_type: String,
    original_name: Option<String>,
    project_id: Option<String>,
    metadata_json: String,
    created_at_ms: u64,
}

#[derive(Debug, Clone)]
struct FeedbackEntry {
    id: String,
    rating: String,
    content: String,
    created_at_ms: u64,
    update_time: Option<String>,
}

#[derive(Debug, Clone)]
struct ReasoningEntry {
    node_id: String,
    content_type: String,
    create_time_ms: u64,
    payload: Value,
}

#[derive(Debug, Clone)]
struct KeptNode {
    id: String,
    external_id: String,
    parent_id: Option<String>,
    branch_id: String,
    branch_role: BranchRole,
    dream_state: DreamState,
    depth: u32,
    seq: u64,
    role: ChatRole,
    content_text: String,
    preview_text: String,
    attachments: Vec<ContentItem>,
    annotations: Vec<InlineAnnotation>,
    reactions: Vec<NodeReaction>,
    metadata: Map<String, Value>,
    created_at_ms: u64,
    raw_target_reply_msg_id: Option<String>,
    raw_target_reply_range: Option<(Option<u32>, Option<u32>)>,
    raw_target_reply_label: Option<String>,
    reasoning_entries: Vec<ReasoningEntry>,
    orphan_reasoning: bool,
}

#[derive(Debug, Clone)]
struct ArtifactBackfill {
    artifact_id: String,
    width: Option<u32>,
    height: Option<u32>,
    source_chat_id: String,
    source_node_id: String,
}

#[derive(Debug, Clone)]
struct BlobArtifactRow {
    artifact_id: String,
    sha256: String,
    byte_len: u64,
    kind: &'static str,
    mime_type: &'static str,
    source_chat_id: String,
    source_node_id: String,
    metadata_json: String,
    created_at_ms: u64,
}

#[derive(Debug, Clone)]
struct PreparedConversation {
    chat_id: String,
    external_id: String,
    project_id: Option<String>,
    title: String,
    pinned: bool,
    starred: bool,
    archived: bool,
    do_not_remember: bool,
    active_branch_id: String,
    active_leaf_node_id: Option<String>,
    metadata_json: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    last_message_at_ms: u64,
    nodes: Vec<KeptNode>,
    blob_rows: Vec<BlobArtifactRow>,
    backfills: Vec<ArtifactBackfill>,
    fts_docs: usize,
    thought_nodes: usize,
    recap_nodes: usize,
    reasoning_archives: usize,
    orphan_placeholders: usize,
    metadata_archives: usize,
    image_items: usize,
    file_items: usize,
    external_placeholders: usize,
    annotations_count: usize,
    feedbacks_count: usize,
    has_branches: bool,
}

#[derive(Deserialize)]
struct RawConversation {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    create_time: Option<f64>,
    #[serde(default)]
    update_time: Option<f64>,
    #[serde(default)]
    current_node: Option<String>,
    #[serde(default)]
    conversation_template_id: Option<String>,
    #[serde(default)]
    default_model_slug: Option<String>,
    #[serde(default)]
    is_archived: Option<bool>,
    #[serde(default)]
    is_starred: Option<bool>,
    #[serde(default)]
    is_do_not_remember: Option<bool>,
    #[serde(default)]
    is_study_mode: Option<bool>,
    #[serde(default)]
    memory_scope: Option<String>,
    #[serde(default)]
    pinned_time: Option<f64>,
    #[serde(default)]
    voice: Option<String>,
    #[serde(default)]
    mapping: HashMap<String, RawMappingNode>,
}

#[derive(Deserialize)]
struct RawMappingNode {
    #[allow(dead_code)]
    id: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    message: Option<RawMessage>,
}

#[derive(Deserialize)]
struct RawMessage {
    id: String,
    #[serde(default)]
    author: RawAuthor,
    #[serde(default)]
    create_time: Option<f64>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    metadata: Option<Map<String, Value>>,
}

#[derive(Default, Deserialize)]
struct RawAuthor {
    #[serde(default)]
    role: String,
    #[serde(default)]
    name: Option<String>,
}

pub async fn import_openai_export(
    storage: &Storage,
    opts: &OpenAiImportOptions,
) -> StorageResult<OpenAiImportReport> {
    let started = Instant::now();
    if !opts.export_dir.is_dir() {
        return Err(StorageError::InvalidArgument(format!(
            "export directory does not exist: {}",
            opts.export_dir.display()
        )));
    }

    let mut report = OpenAiImportReport {
        dry_run: opts.dry_run,
        ..Default::default()
    };

    // 1. Load lightweight auxiliary indices.
    let asset_names = load_asset_file_names(&opts.export_dir)?;
    let (library_map, library_projects) = load_library_files(&opts.export_dir)?;
    report.library_files_indexed = library_map.len();
    let feedback_map = load_message_feedback(&opts.export_dir)?;

    let mut shard_paths = collect_conversation_shards(&opts.export_dir)?;
    shard_paths.sort();
    report.shards_scanned = shard_paths.len();

    let dat_paths = collect_dat_files(&opts.export_dir)?;
    report.dat_files_found = dat_paths.len();

    for name in [
        "group_chats.json",
        "codex.json",
        "shared_conversations.json",
        "conversation_summaries.json",
        "sectioned_conversations.json",
        "pages",
        "sites",
        "ads.json",
    ] {
        if opts.export_dir.join(name).exists() {
            report.unimported_aux_files.push(name.to_string());
        }
    }

    // Track library files without matching `.dat`.
    report.library_files_missing_dat = library_map
        .keys()
        .filter(|fid| !dat_paths.contains_key(*fid))
        .count();

    // 2. Load existing external refs for O(1) idempotency.
    let (mut existing_projects, existing_chats, mut dat_map) = load_existing_refs(storage).await?;

    // Build project set from library_files upfront (conversations may add more `g-p-*` IDs).
    let mut known_projects: HashSet<String> = library_projects;

    // 3. Ingest `.dat` files into ArtifactStore (4-thread streaming SHA-256).
    if !opts.dry_run {
        let mut pending_dats = Vec::new();
        for (stem, path) in &dat_paths {
            if dat_map.contains_key(stem) {
                report.dat_files_skipped_existing += 1;
                continue;
            }
            pending_dats.push((stem.clone(), path.clone()));
        }

        // First ensure projects discovered in library_files exist before inserting artifacts referencing them.
        if !known_projects.is_empty() {
            let mut to_create: Vec<String> = known_projects
                .iter()
                .filter(|gid| !existing_projects.contains(*gid))
                .cloned()
                .collect();
            to_create.sort();
            report.projects_skipped_existing += known_projects.len() - to_create.len();
            if !to_create.is_empty() {
                insert_projects_batch(storage, to_create.clone()).await?;
                for gid in to_create {
                    existing_projects.insert(gid);
                    report.projects_created += 1;
                }
            }
        }

        if !pending_dats.is_empty() {
            let ingested = ingest_dat_files_parallel(
                storage,
                &pending_dats,
                &asset_names,
                &library_map,
                &existing_projects,
            )?;
            report.dat_files_ingested = ingested.rows.len();
            report.dat_files_deduplicated = ingested.deduplicated;
            report.dat_bytes_processed = ingested.total_bytes;

            for chunk in ingested.rows.chunks(ARTIFACT_BATCH_SIZE) {
                insert_artifact_meta_batch(storage, chunk.to_vec()).await?;
            }
            for row in ingested.rows {
                dat_map.insert(
                    row.stem,
                    IngestedDat {
                        artifact_id: row.artifact_id,
                        byte_len: row.byte_len,
                        mime_type: row.mime_type,
                        original_name: row.original_name,
                    },
                );
            }
        }
    } else {
        for (stem, path) in &dat_paths {
            let byte_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            report.dat_bytes_processed = report.dat_bytes_processed.saturating_add(byte_len);
            if !dat_map.contains_key(stem) {
                let lib = library_map.get(stem);
                let orig = lib
                    .and_then(|l| l.file_name.clone())
                    .or_else(|| asset_names.get(stem).cloned());
                let mime = lib
                    .and_then(|l| l.mime_type.clone())
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                dat_map.insert(
                    stem.clone(),
                    IngestedDat {
                        artifact_id: format!("dry_{stem}"),
                        byte_len,
                        mime_type: mime,
                        original_name: orig,
                    },
                );
            }
        }
    }

    // 4. Stream conversations shard-by-shard to bound peak RAM.
    let mut conv_batch: Vec<PreparedConversation> = Vec::with_capacity(CONV_BATCH_SIZE);
    for shard_path in &shard_paths {
        let raw_bytes = fs::read(shard_path)?;
        let convs: Vec<RawConversation> = serde_json::from_slice(&raw_bytes)?;
        drop(raw_bytes);

        // Ensure any newly discovered `g-p-*` project templates exist before inserting chats.
        let mut new_projects = Vec::new();
        for conv in &convs {
            if let Some(ref tpl) = conv.conversation_template_id
                && tpl.starts_with("g-p-")
                && known_projects.insert(tpl.clone())
                && !existing_projects.contains(tpl)
            {
                new_projects.push(tpl.clone());
            }
        }
        if !new_projects.is_empty() {
            new_projects.sort();
            if !opts.dry_run {
                insert_projects_batch(storage, new_projects.clone()).await?;
            }
            for gid in new_projects {
                existing_projects.insert(gid);
                report.projects_created += 1;
            }
        }

        for conv in convs {
            report.conversations_total += 1;
            if existing_chats.contains(&conv.id) {
                report.conversations_skipped_existing += 1;
                continue;
            }

            let prepared = prepare_conversation(
                storage,
                conv,
                &dat_map,
                &feedback_map,
                &asset_names,
                opts.dry_run,
            )?;

            if prepared.do_not_remember {
                report.conversations_do_not_remember += 1;
            }
            if prepared.has_branches {
                report.conversations_with_branches += 1;
            }
            report.nodes_kept += prepared.nodes.len();
            for n in &prepared.nodes {
                match n.dream_state {
                    DreamState::Pending => report.nodes_dream_pending += 1,
                    DreamState::Skipped | DreamState::Digested => report.nodes_dream_skipped += 1,
                }
            }
            report.fts_docs_indexed += prepared.fts_docs;
            report.reasoning_thought_nodes_collapsed += prepared.thought_nodes;
            report.reasoning_recap_nodes_collapsed += prepared.recap_nodes;
            report.reasoning_archives_written += prepared.reasoning_archives;
            report.reasoning_orphan_placeholders += prepared.orphan_placeholders;
            report.metadata_archives_written += prepared.metadata_archives;
            report.image_items_linked += prepared.image_items;
            report.file_items_linked += prepared.file_items;
            report.external_media_placeholders += prepared.external_placeholders;
            report.annotations_linked += prepared.annotations_count;
            report.feedbacks_linked += prepared.feedbacks_count;
            report.conversations_imported += 1;

            if !opts.dry_run {
                conv_batch.push(prepared);
                if conv_batch.len() >= CONV_BATCH_SIZE {
                    let flush = std::mem::take(&mut conv_batch);
                    insert_conversations_batch(storage, flush).await?;
                }
            }
        }
    }

    if !opts.dry_run && !conv_batch.is_empty() {
        insert_conversations_batch(storage, conv_batch).await?;
    }

    report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);

    if !opts.dry_run
        && let Some(dir) = &opts.summary_dir
    {
        fs::create_dir_all(dir)?;
        let out = dir.join(format!("openai_chatgpt_{}.json", now_epoch_ms()));
        let bytes = serde_json::to_vec_pretty(&report)?;
        crate::atomic_fs::atomic_write_bytes(&out, &bytes)?;
    }

    Ok(report)
}

// ---------------------------------------------------------------------------
// Auxiliary JSON loaders
// ---------------------------------------------------------------------------

fn load_asset_file_names(export_dir: &Path) -> StorageResult<HashMap<String, String>> {
    let path = export_dir.join("conversation_asset_file_names.json");
    if !path.is_file() {
        return Ok(HashMap::new());
    }
    let raw: BTreeMap<String, String> = serde_json::from_slice(&fs::read(path)?)?;
    let mut out = HashMap::with_capacity(raw.len());
    for (k, v) in raw {
        let stem = Path::new(&k)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&k)
            .to_string();
        if !v.trim().is_empty() {
            out.insert(stem, v);
        }
    }
    Ok(out)
}

fn load_library_files(
    export_dir: &Path,
) -> StorageResult<(HashMap<String, LibraryFileInfo>, HashSet<String>)> {
    let path = export_dir.join("library_files.json");
    if !path.is_file() {
        return Ok((HashMap::new(), HashSet::new()));
    }
    let items: Vec<Value> = serde_json::from_slice(&fs::read(path)?)?;
    let mut map = HashMap::with_capacity(items.len());
    let mut projects = HashSet::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(file_id) = obj.get("file_id").and_then(Value::as_str) else {
            continue;
        };
        let gizmo_id = obj
            .get("gizmo_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let is_project = obj
            .get("is_project")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_project
            && let Some(ref gid) = gizmo_id
            && gid.starts_with("g-p-")
        {
            projects.insert(gid.clone());
        }
        map.insert(
            file_id.to_string(),
            LibraryFileInfo {
                file_name: obj
                    .get("file_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string),
                mime_type: obj
                    .get("mime_type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string),
                gizmo_id,
                is_project,
                category: obj
                    .get("library_file_category")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                artifact_type: obj
                    .get("library_artifact_type")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                origination_thread_id: obj
                    .get("origination_thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                origination_message_id: obj
                    .get("origination_message_id")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                created_at: obj
                    .get("created_at")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
        );
    }
    Ok((map, projects))
}

fn load_message_feedback(export_dir: &Path) -> StorageResult<HashMap<String, FeedbackEntry>> {
    let path = export_dir.join("message_feedback.json");
    if !path.is_file() {
        return Ok(HashMap::new());
    }
    let items: Vec<Value> = serde_json::from_slice(&fs::read(path)?)?;
    let mut out = HashMap::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let rating = obj
            .get("rating")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let content = obj
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let update_time = obj
            .get("update_time")
            .and_then(Value::as_str)
            .map(str::to_string);
        out.insert(
            id.to_string(),
            FeedbackEntry {
                id: id.to_string(),
                rating,
                content,
                created_at_ms: now_epoch_ms(),
                update_time,
            },
        );
    }
    Ok(out)
}

fn collect_conversation_shards(export_dir: &Path) -> StorageResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(export_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if (name.starts_with("conversations-") && name.ends_with(".json"))
            || name == "conversations.json"
        {
            out.push(path);
        }
    }
    Ok(out)
}

fn collect_dat_files(export_dir: &Path) -> StorageResult<HashMap<String, PathBuf>> {
    let mut out = HashMap::new();
    for entry in fs::read_dir(export_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|s| s.to_str()) != Some("dat") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            out.insert(stem.to_string(), path);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Existing refs & parallel `.dat` ingestion
// ---------------------------------------------------------------------------

async fn load_existing_refs(
    storage: &Storage,
) -> StorageResult<(HashSet<String>, HashSet<String>, HashMap<String, IngestedDat>)> {
    storage
        .db()
        .read_interactive(|conn| {
            let mut projects = HashSet::new();
            let mut stmt = conn.prepare(
                "SELECT external_id FROM projects WHERE external_source = ?1 AND external_id IS NOT NULL",
            )?;
            let mut rows = stmt.query(params![OPENAI_SOURCE])?;
            while let Some(row) = rows.next()? {
                projects.insert(row.get::<_, String>(0)?);
            }

            let mut chats = HashSet::new();
            let mut stmt = conn.prepare(
                "SELECT external_id FROM chats WHERE external_source = ?1 AND external_id IS NOT NULL",
            )?;
            let mut rows = stmt.query(params![OPENAI_SOURCE])?;
            while let Some(row) = rows.next()? {
                chats.insert(row.get::<_, String>(0)?);
            }

            let mut dats = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT external_id, artifact_id, byte_len, mime_type, original_name
                 FROM artifacts
                 WHERE external_source = ?1 AND external_id IS NOT NULL",
            )?;
            let mut rows = stmt.query(params![OPENAI_SOURCE])?;
            while let Some(row) = rows.next()? {
                dats.insert(
                    row.get::<_, String>(0)?,
                    IngestedDat {
                        artifact_id: row.get(1)?,
                        byte_len: crate::time::i64_to_u64(row.get(2)?),
                        mime_type: row.get(3)?,
                        original_name: row.get(4)?,
                    },
                );
            }
            Ok((projects, chats, dats))
        })
        .await
}

struct DatIngestBatch {
    rows: Vec<PendingDatMeta>,
    deduplicated: usize,
    total_bytes: u64,
}

fn ingest_dat_files_parallel(
    storage: &Storage,
    pending: &[(String, PathBuf)],
    asset_names: &HashMap<String, String>,
    library_map: &HashMap<String, LibraryFileInfo>,
    existing_projects: &HashSet<String>,
) -> StorageResult<DatIngestBatch> {
    let cursor = AtomicUsize::new(0);
    let results: Mutex<Vec<PendingDatMeta>> = Mutex::new(Vec::with_capacity(pending.len()));
    let dedup_count = AtomicUsize::new(0);
    let total_bytes = std::sync::atomic::AtomicU64::new(0);
    let first_err: Mutex<Option<StorageError>> = Mutex::new(None);
    let store = storage.artifacts();
    let now = now_epoch_ms();

    let workers = DAT_INGEST_WORKERS.min(pending.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut head = [0u8; 64];
                loop {
                    if first_err
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_some()
                    {
                        break;
                    }
                    let idx = cursor.fetch_add(1, Ordering::Relaxed);
                    if idx >= pending.len() {
                        break;
                    }
                    let (stem, path) = &pending[idx];
                    let res = (|| -> StorageResult<PendingDatMeta> {
                        let head_len = {
                            let mut f = File::open(path)?;
                            f.read(&mut head)?
                        };
                        let file = File::open(path)?;
                        let blob_ref = store.put_reader(BufReader::with_capacity(64 * 1024, file))?;
                        if blob_ref.deduplicated {
                            dedup_count.fetch_add(1, Ordering::Relaxed);
                        }
                        total_bytes.fetch_add(blob_ref.byte_len, Ordering::Relaxed);

                        let lib = library_map.get(stem);
                        let original_name = lib
                            .and_then(|l| l.file_name.clone())
                            .or_else(|| asset_names.get(stem).cloned());
                        let mime_type = lib
                            .and_then(|l| l.mime_type.clone())
                            .filter(|m| !m.trim().is_empty() && m != "application/octet-stream")
                            .unwrap_or_else(|| sniff_mime_type(&head[..head_len]).to_string());
                        let kind = if mime_type.starts_with("image/") {
                            "image"
                        } else if lib.is_some() {
                            "library_file"
                        } else {
                            "conversation_attachment"
                        }
                        .to_string();
                        let project_id = lib
                            .filter(|l| l.is_project)
                            .and_then(|l| l.gizmo_id.as_deref())
                            .filter(|gid| existing_projects.contains(*gid))
                            .map(project_id_for_openai);
                        let mut meta = Map::new();
                        meta.insert("source".into(), json!(OPENAI_SOURCE));
                        meta.insert("external_id".into(), json!(stem));
                        if let Some(l) = lib {
                            if let Some(ref c) = l.category {
                                meta.insert("library_file_category".into(), json!(c));
                            }
                            if let Some(ref at) = l.artifact_type {
                                meta.insert("library_artifact_type".into(), json!(at));
                            }
                            if let Some(ref gid) = l.gizmo_id {
                                meta.insert("gizmo_id".into(), json!(gid));
                            }
                            if let Some(ref tid) = l.origination_thread_id {
                                meta.insert("origination_thread_id".into(), json!(tid));
                            }
                            if let Some(ref mid) = l.origination_message_id {
                                meta.insert("origination_message_id".into(), json!(mid));
                            }
                            if let Some(ref ca) = l.created_at {
                                meta.insert("library_created_at".into(), json!(ca));
                            }
                        }

                        Ok(PendingDatMeta {
                            stem: stem.clone(),
                            artifact_id: blob_ref.artifact_id,
                            sha256: blob_ref.sha256,
                            byte_len: blob_ref.byte_len,
                            kind,
                            mime_type,
                            original_name,
                            project_id,
                            metadata_json: serde_json::to_string(&Value::Object(meta))?,
                            created_at_ms: now,
                        })
                    })();

                    match res {
                        Ok(row) => results
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(row),
                        Err(err) => {
                            let mut guard = first_err
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if guard.is_none() {
                                *guard = Some(err);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Some(err) = first_err
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(err);
    }

    Ok(DatIngestBatch {
        rows: results
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        deduplicated: dedup_count.load(Ordering::Relaxed),
        total_bytes: total_bytes.load(Ordering::Relaxed),
    })
}

// ---------------------------------------------------------------------------
// Conversation tree reconstruction & lossless normalization
// ---------------------------------------------------------------------------

fn project_id_for_openai(template_id: &str) -> String {
    format!("proj_oa_{template_id}")
}

fn chat_id_for_openai(conv_id: &str) -> String {
    format!("chat_oa_{conv_id}")
}

fn node_id_for_openai(conv_id: &str, orig_node_id: &str) -> String {
    format!("node_oa_{conv_id}_{orig_node_id}")
}

fn float_secs_to_ms(ts: Option<f64>) -> u64 {
    match ts {
        Some(v) if v.is_finite() && v > 0.0 => (v * 1000.0).round() as u64,
        _ => 0,
    }
}

fn prepare_conversation(
    storage: &Storage,
    conv: RawConversation,
    dat_map: &HashMap<String, IngestedDat>,
    feedback_map: &HashMap<String, FeedbackEntry>,
    asset_names: &HashMap<String, String>,
    dry_run: bool,
) -> StorageResult<PreparedConversation> {
    let chat_id = chat_id_for_openai(&conv.id);
    let project_id = conv
        .conversation_template_id
        .as_deref()
        .filter(|t| t.starts_with("g-p-"))
        .map(project_id_for_openai);
    let title = conv
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled ChatGPT Chat")
        .to_string();
    let pinned = conv.pinned_time.is_some();
    let starred = conv.is_starred.unwrap_or(false);
    let archived = conv.is_archived.unwrap_or(false);
    let do_not_remember = conv.is_do_not_remember.unwrap_or(false);
    let created_at_ms = float_secs_to_ms(conv.create_time);
    let mut updated_at_ms = float_secs_to_ms(conv.update_time).max(created_at_ms);

    // Reconstruct parent -> children map (2026 OpenAI exports omit `children`).
    let mut children: HashMap<Option<&str>, Vec<&str>> = HashMap::with_capacity(conv.mapping.len());
    for (nid, node) in &conv.mapping {
        let parent_key = node
            .parent
            .as_deref()
            .filter(|p| conv.mapping.contains_key(*p));
        children.entry(parent_key).or_default().push(nid.as_str());
    }
    for kids in children.values_mut() {
        kids.sort_by(|a, b| {
            let ta = float_secs_to_ms(conv.mapping[*a].message.as_ref().and_then(|m| m.create_time));
            let tb = float_secs_to_ms(conv.mapping[*b].message.as_ref().and_then(|m| m.create_time));
            ta.cmp(&tb).then_with(|| a.cmp(b))
        });
    }

    let has_branches = children.values().any(|kids| kids.len() > 1);

    // Active lineage from `current_node` back to root.
    let mut active_lineage: HashSet<&str> = HashSet::new();
    let mut cur = conv.current_node.as_deref();
    while let Some(id) = cur {
        if !active_lineage.insert(id) {
            break; // Guard against malformed cycles.
        }
        cur = conv.mapping.get(id).and_then(|n| n.parent.as_deref());
    }

    let active_branch_id = format!("br_oa_{}_main", conv.id);
    let mut next_branch_num = 1usize;
    let mut next_seq = 1u64;
    let mut kept_nodes: Vec<KeptNode> = Vec::new();
    let mut orig_to_kept: HashMap<String, String> = HashMap::new();
    let mut blob_rows: Vec<BlobArtifactRow> = Vec::new();
    let mut backfills: Vec<ArtifactBackfill> = Vec::new();

    let mut thought_nodes = 0usize;
    let mut recap_nodes = 0usize;
    let mut reasoning_archives = 0usize;
    let mut orphan_placeholders = 0usize;
    let mut metadata_archives = 0usize;
    let mut image_items = 0usize;
    let mut file_items = 0usize;
    let mut external_placeholders = 0usize;
    let mut feedbacks_count = 0usize;
    let mut last_message_at_ms = created_at_ms;
    let mut active_leaf_node_id: Option<String> = None;

    let mut stack: Vec<Frame<'_>> = Vec::new();
    if let Some(roots) = children.get(&None) {
        for (i, root_id) in roots.iter().rev().enumerate() {
            let is_active = active_lineage.contains(*root_id);
            let branch_id = if is_active || roots.len() == 1 && i == roots.len() - 1 {
                active_branch_id.clone()
            } else {
                let bid = format!("br_oa_{}_{next_branch_num}", conv.id);
                next_branch_num += 1;
                bid
            };
            stack.push(Frame {
                orig_id: root_id,
                parent_kept_id: None,
                branch_id,
                branch_role: if is_active {
                    BranchRole::Active
                } else {
                    BranchRole::Superseded
                },
                depth: 0,
                pending_reasoning: Vec::new(),
            });
        }
    }

    while let Some(frame) = stack.pop() {
        let Some(raw_node) = conv.mapping.get(frame.orig_id) else {
            continue;
        };
        let kids = children.get(&Some(frame.orig_id)).map(Vec::as_slice).unwrap_or(&[]);

        let Some(msg) = &raw_node.message else {
            // Skip `message: null` root/structural nodes without breaking parent lineage.
            push_children(
                &mut stack,
                kids,
                &active_lineage,
                &conv.id,
                &active_branch_id,
                &mut next_branch_num,
                frame.parent_kept_id,
                &frame.branch_id,
                frame.branch_role,
                frame.depth,
                frame.pending_reasoning,
            );
            continue;
        };

        let msg_ts = float_secs_to_ms(msg.create_time);
        if msg_ts > last_message_at_ms {
            last_message_at_ms = msg_ts;
        }
        if msg_ts > updated_at_ms {
            updated_at_ms = msg_ts;
        }

        let content_obj = msg.content.as_ref().and_then(Value::as_object);
        let content_type = content_obj
            .and_then(|o| o.get("content_type"))
            .and_then(Value::as_str)
            .unwrap_or("text");

        let is_reasoning_node = matches!(content_type, "thoughts" | "reasoning_recap")
            && msg.author.role == "assistant";

        if is_reasoning_node {
            if content_type == "thoughts" {
                thought_nodes += 1;
            } else {
                recap_nodes += 1;
            }
            let mut acc = frame.pending_reasoning;
            acc.push(ReasoningEntry {
                node_id: msg.id.clone(),
                content_type: content_type.to_string(),
                create_time_ms: msg_ts,
                payload: msg.content.clone().unwrap_or(Value::Null),
            });

            // Check if any child continues this same assistant turn; if all children
            // are user turns or there are no children, flush as a lightweight orphan node.
            let continues_assistant = kids.iter().any(|kid_id| {
                conv.mapping
                    .get(*kid_id)
                    .and_then(|k| k.message.as_ref())
                    .is_some_and(|km| km.author.role == "assistant")
            });

            if !kids.is_empty() && continues_assistant {
                push_children(
                    &mut stack,
                    kids,
                    &active_lineage,
                    &conv.id,
                    &active_branch_id,
                    &mut next_branch_num,
                    frame.parent_kept_id,
                    &frame.branch_id,
                    frame.branch_role,
                    frame.depth,
                    acc,
                );
                continue;
            }

            // Flush orphan reasoning chain so nothing is lost on interrupted/cancelled turns.
            orphan_placeholders += 1;
            let node_id = node_id_for_openai(&conv.id, frame.orig_id);
            let seq = next_seq;
            next_seq += 1;
            let mut meta = Map::new();
            meta.insert("external_source".into(), json!(OPENAI_SOURCE));
            meta.insert("external_id".into(), json!(msg.id));
            meta.insert("content_type".into(), json!(content_type));
            meta.insert("imported_orphan_reasoning".into(), json!(true));
            if let Some(m) = msg.metadata.as_ref().and_then(|m| m.get("model_slug")) {
                meta.insert("model_slug".into(), m.clone());
            }
            if active_lineage.contains(frame.orig_id) {
                active_leaf_node_id = Some(node_id.clone());
            }
            orig_to_kept.insert(msg.id.clone(), node_id.clone());
            kept_nodes.push(KeptNode {
                id: node_id.clone(),
                external_id: msg.id.clone(),
                parent_id: frame.parent_kept_id,
                branch_id: frame.branch_id.clone(),
                branch_role: frame.branch_role,
                dream_state: DreamState::Skipped,
                depth: frame.depth,
                seq,
                role: ChatRole::Assistant,
                content_text: String::new(),
                preview_text: "[历史思考记录]".to_string(),
                attachments: Vec::new(),
                annotations: Vec::new(),
                reactions: Vec::new(),
                metadata: meta,
                created_at_ms: msg_ts,
                raw_target_reply_msg_id: None,
                raw_target_reply_range: None,
                raw_target_reply_label: None,
                reasoning_entries: acc,
                orphan_reasoning: true,
            });
            push_children(
                &mut stack,
                kids,
                &active_lineage,
                &conv.id,
                &active_branch_id,
                &mut next_branch_num,
                Some(node_id),
                &frame.branch_id,
                frame.branch_role,
                frame.depth.saturating_add(1),
                Vec::new(),
            );
            continue;
        }

        // Regular kept message (`user`, `assistant`, or `user_editable_context`).
        let role = if content_type == "user_editable_context" {
            ChatRole::System
        } else {
            match msg.author.role.as_str() {
                "assistant" => ChatRole::Assistant,
                "system" => ChatRole::System,
                "tool" => ChatRole::Tool,
                _ => ChatRole::User,
            }
        };

        let mut meta = msg.metadata.clone().unwrap_or_default();
        let raw_target_reply_msg_id = meta
            .get("targeted_reply_source_message_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let raw_target_reply_range = meta
            .get("targeted_reply_source_range")
            .and_then(Value::as_object)
            .map(|o| {
                let start = o
                    .get("start")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                let end = o
                    .get("end")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                (start, end)
            });
        let raw_target_reply_label = meta
            .get("targeted_reply_label")
            .and_then(Value::as_str)
            .map(str::to_string);

        let node_id = node_id_for_openai(&conv.id, frame.orig_id);
        let (content_text, attachments, node_backfills, img_c, file_c, ext_c) =
            extract_content_and_attachments(
                content_type,
                content_obj,
                &meta,
                dat_map,
                asset_names,
                &chat_id,
                &node_id,
            );
        image_items += img_c;
        file_items += file_c;
        external_placeholders += ext_c;
        backfills.extend(node_backfills);

        // Preserve any non-empty reasoning attached to this assistant turn (else flush if transitioning to user).
        let mut attached_reasoning = Vec::new();
        let orphan_here = false;
        let mut parent_kept = frame.parent_kept_id;
        let mut depth = frame.depth;
        if role == ChatRole::Assistant {
            attached_reasoning = frame.pending_reasoning;
        } else if !frame.pending_reasoning.is_empty() {
            orphan_placeholders += 1;
            let ph_id = format!("{node_id}_orphan_r");
            let ph_seq = next_seq;
            next_seq += 1;
            let mut ph_meta = Map::new();
            ph_meta.insert("external_source".into(), json!(OPENAI_SOURCE));
            ph_meta.insert("imported_orphan_reasoning".into(), json!(true));
            kept_nodes.push(KeptNode {
                id: ph_id.clone(),
                external_id: format!("{}_orphan_r", msg.id),
                parent_id: parent_kept,
                branch_id: frame.branch_id.clone(),
                branch_role: frame.branch_role,
                dream_state: DreamState::Skipped,
                depth,
                seq: ph_seq,
                role: ChatRole::Assistant,
                content_text: String::new(),
                preview_text: "[历史思考记录]".to_string(),
                attachments: Vec::new(),
                annotations: Vec::new(),
                reactions: Vec::new(),
                metadata: ph_meta,
                created_at_ms: msg_ts,
                raw_target_reply_msg_id: None,
                raw_target_reply_range: None,
                raw_target_reply_label: None,
                reasoning_entries: frame.pending_reasoning,
                orphan_reasoning: true,
            });
            parent_kept = Some(ph_id);
            depth = depth.saturating_add(1);
        }

        let seq = next_seq;
        next_seq += 1;

        meta.insert("external_source".into(), json!(OPENAI_SOURCE));
        meta.insert("external_id".into(), json!(msg.id));
        meta.insert("content_type".into(), json!(content_type));
        if let Some(ref author_name) = msg.author.name
            && !author_name.trim().is_empty()
        {
            meta.insert("author_name".into(), json!(author_name));
        }
        // Avoid duplicating `attachments` blob metadata if already normalized, keep concise original metadata.
        meta.remove("parent_id");

        let mut reactions = Vec::new();
        if let Some(fb) = feedback_map.get(&msg.id) {
            feedbacks_count += 1;
            let emoji = match fb.rating.as_str() {
                "thumbs_up" => "👍",
                "thumbs_down" => "👎",
                other => other,
            };
            if !emoji.is_empty() {
                reactions.push(NodeReaction {
                    emoji: emoji.to_string(),
                    actor: "user".to_string(),
                    created_at_ms: fb.created_at_ms,
                });
            }
            meta.insert(
                "imported_feedback".into(),
                json!({
                    "id": fb.id,
                    "rating": fb.rating,
                    "content": fb.content,
                    "update_time": fb.update_time,
                }),
            );
        }

        let dream_state = if do_not_remember
            || (content_text.trim().is_empty() && attachments.is_empty())
        {
            DreamState::Skipped
        } else {
            DreamState::Pending
        };

        let preview_text = if !content_text.trim().is_empty() {
            make_preview_text(&content_text)
        } else if !attachments.is_empty() {
            "[附件]".to_string()
        } else {
            String::new()
        };

        if active_lineage.contains(frame.orig_id) {
            active_leaf_node_id = Some(node_id.clone());
        }
        orig_to_kept.insert(msg.id.clone(), node_id.clone());

        kept_nodes.push(KeptNode {
            id: node_id.clone(),
            external_id: msg.id.clone(),
            parent_id: parent_kept,
            branch_id: frame.branch_id.clone(),
            branch_role: frame.branch_role,
            dream_state,
            depth,
            seq,
            role,
            content_text,
            preview_text,
            attachments,
            annotations: Vec::new(),
            reactions,
            metadata: meta,
            created_at_ms: msg_ts,
            raw_target_reply_msg_id,
            raw_target_reply_range,
            raw_target_reply_label,
            reasoning_entries: attached_reasoning,
            orphan_reasoning: orphan_here,
        });

        push_children(
            &mut stack,
            kids,
            &active_lineage,
            &conv.id,
            &active_branch_id,
            &mut next_branch_num,
            Some(node_id),
            &frame.branch_id,
            frame.branch_role,
            depth.saturating_add(1),
            Vec::new(),
        );
    }

    // Second pass within conversation: resolve targeted replies -> InlineAnnotation,
    // archive imported reasoning blobs, and offload oversized metadata (> 16 KiB).
    let mut annotations_count = 0usize;
    let mut fts_docs = 0usize;
    for node in &mut kept_nodes {
        if let Some(target_orig) = node.raw_target_reply_msg_id.take()
            && let Some(target_kept) = orig_to_kept.get(&target_orig)
        {
            let (start_offset, end_offset) = node.raw_target_reply_range.unwrap_or((None, None));
            node.annotations.push(InlineAnnotation {
                id: format!("ann_oa_{}", node.external_id),
                reply: true,
                target_node_id: target_kept.clone(),
                quote: node.raw_target_reply_label.clone().unwrap_or_default(),
                note: String::new(),
                start_offset,
                end_offset,
                source_file: None,
                source_line: None,
            });
            annotations_count += 1;
        }

        if !node.reasoning_entries.is_empty() {
            reasoning_archives += 1;
            let mut thought_items_count = 0usize;
            let mut recap_count = 0usize;
            let mut last_recap: Option<String> = None;
            let mut src_ids = Vec::with_capacity(node.reasoning_entries.len());
            let mut serialized_items = Vec::with_capacity(node.reasoning_entries.len());
            for entry in &node.reasoning_entries {
                src_ids.push(entry.node_id.clone());
                if entry.content_type == "thoughts" {
                    if let Some(arr) = entry.payload.get("thoughts").and_then(Value::as_array) {
                        thought_items_count += arr.len();
                    }
                } else if entry.content_type == "reasoning_recap" {
                    recap_count += 1;
                    if let Some(s) = entry.payload.get("content").and_then(Value::as_str) {
                        last_recap = Some(s.to_string());
                    }
                }
                serialized_items.push(json!({
                    "node_id": entry.node_id,
                    "content_type": entry.content_type,
                    "create_time_ms": entry.create_time_ms,
                    "content": entry.payload,
                }));
            }
            let archive_payload = json!({
                "source": OPENAI_SOURCE,
                "chat_external_id": conv.id,
                "attached_node_external_id": node.external_id,
                "orphan": node.orphan_reasoning,
                "items": serialized_items,
            });
            let archive_bytes = serde_json::to_vec(&archive_payload)?;
            let artifact_id = if dry_run {
                "dry_reasoning_archive".to_string()
            } else {
                let blob_ref = storage.artifacts().put_bytes(&archive_bytes)?;
                blob_rows.push(BlobArtifactRow {
                    artifact_id: blob_ref.artifact_id.clone(),
                    sha256: blob_ref.sha256,
                    byte_len: blob_ref.byte_len,
                    kind: "imported_reasoning_archive",
                    mime_type: "application/json",
                    source_chat_id: chat_id.clone(),
                    source_node_id: node.id.clone(),
                    metadata_json: json!({
                        "source": OPENAI_SOURCE,
                        "thought_items_count": thought_items_count,
                        "recap_count": recap_count,
                    })
                    .to_string(),
                    created_at_ms: node.created_at_ms,
                });
                blob_ref.artifact_id
            };
            node.metadata.insert(
                "imported_reasoning".into(),
                json!({
                    "artifact_id": artifact_id,
                    "source_node_ids": src_ids,
                    "thought_items_count": thought_items_count,
                    "recap_count": recap_count,
                    "recap": last_recap,
                }),
            );
            node.reasoning_entries.clear();
        }

        let meta_bytes = serde_json::to_vec(&node.metadata)?;
        if meta_bytes.len() > MAX_INLINE_NODE_METADATA_BYTES {
            metadata_archives += 1;
            let mut bulky = Map::new();
            for key in [
                "search_result_groups",
                "content_references",
                "image_results",
                "code_blocks",
                "tool_icons",
                "conversation_context_citation_metadata",
                "serialization_metadata",
                "view_state",
            ] {
                if let Some(v) = node.metadata.remove(key) {
                    bulky.insert(key.to_string(), v);
                }
            }
            if !bulky.is_empty() {
                let bulky_bytes = serde_json::to_vec(&Value::Object(bulky))?;
                let artifact_id = if dry_run {
                    "dry_metadata_archive".to_string()
                } else {
                    let blob_ref = storage.artifacts().put_bytes(&bulky_bytes)?;
                    blob_rows.push(BlobArtifactRow {
                        artifact_id: blob_ref.artifact_id.clone(),
                        sha256: blob_ref.sha256,
                        byte_len: blob_ref.byte_len,
                        kind: "imported_node_metadata",
                        mime_type: "application/json",
                        source_chat_id: chat_id.clone(),
                        source_node_id: node.id.clone(),
                        metadata_json: json!({ "source": OPENAI_SOURCE }).to_string(),
                        created_at_ms: node.created_at_ms,
                    });
                    blob_ref.artifact_id
                };
                node.metadata
                    .insert("imported_metadata_artifact_id".into(), json!(artifact_id));
            }
        }

        if matches!(node.role, ChatRole::User | ChatRole::Assistant)
            && !node.content_text.trim().is_empty()
        {
            fts_docs += 1;
        }
    }

    let mut chat_meta = Map::new();
    chat_meta.insert("external_source".into(), json!(OPENAI_SOURCE));
    chat_meta.insert("external_id".into(), json!(conv.id));
    if let Some(v) = conv.default_model_slug {
        chat_meta.insert("default_model_slug".into(), json!(v));
    }
    if let Some(v) = conv.conversation_template_id {
        chat_meta.insert("conversation_template_id".into(), json!(v));
    }
    if let Some(v) = conv.is_study_mode {
        chat_meta.insert("is_study_mode".into(), json!(v));
    }
    if let Some(v) = conv.memory_scope {
        chat_meta.insert("memory_scope".into(), json!(v));
    }
    if let Some(v) = conv.pinned_time {
        chat_meta.insert("pinned_time_ms".into(), json!(float_secs_to_ms(Some(v))));
    }
    if let Some(v) = conv.voice {
        chat_meta.insert("voice".into(), json!(v));
    }
    chat_meta.insert("is_starred".into(), json!(starred));
    chat_meta.insert("is_do_not_remember".into(), json!(do_not_remember));

    Ok(PreparedConversation {
        chat_id,
        external_id: conv.id,
        project_id,
        title,
        pinned,
        starred,
        archived,
        do_not_remember,
        active_branch_id,
        active_leaf_node_id,
        metadata_json: serde_json::to_string(&Value::Object(chat_meta))?,
        created_at_ms,
        updated_at_ms,
        last_message_at_ms,
        nodes: kept_nodes,
        blob_rows,
        backfills,
        fts_docs,
        thought_nodes,
        recap_nodes,
        reasoning_archives,
        orphan_placeholders,
        metadata_archives,
        image_items,
        file_items,
        external_placeholders,
        annotations_count,
        feedbacks_count,
        has_branches,
    })
}

#[allow(clippy::too_many_arguments)]
fn push_children<'a>(
    stack: &mut Vec<Frame<'a>>,
    kids: &[&'a str],
    active_lineage: &HashSet<&str>,
    conv_id: &str,
    active_branch_id: &str,
    next_branch_num: &mut usize,
    parent_kept_id: Option<String>,
    parent_branch_id: &str,
    parent_branch_role: BranchRole,
    next_depth: u32,
    pending_reasoning: Vec<ReasoningEntry>,
) {
    if kids.is_empty() {
        return;
    }
    if kids.len() == 1 {
        let kid = kids[0];
        let is_active = active_lineage.contains(kid);
        let (branch_id, branch_role) = if is_active {
            (active_branch_id.to_string(), BranchRole::Active)
        } else {
            (parent_branch_id.to_string(), parent_branch_role)
        };
        stack.push(Frame {
            orig_id: kid,
            parent_kept_id,
            branch_id,
            branch_role,
            depth: next_depth,
            pending_reasoning,
        });
        return;
    }
    // Multiple children: keep active path on active_branch_id, fork distinct branch IDs for siblings.
    for kid in kids.iter().rev() {
        let is_active = active_lineage.contains(*kid);
        let (branch_id, branch_role) = if is_active {
            (active_branch_id.to_string(), BranchRole::Active)
        } else {
            let bid = format!("br_oa_{conv_id}_{}", *next_branch_num);
            *next_branch_num += 1;
            (bid, BranchRole::Superseded)
        };
        stack.push(Frame {
            orig_id: kid,
            parent_kept_id: parent_kept_id.clone(),
            branch_id,
            branch_role,
            depth: next_depth,
            pending_reasoning: pending_reasoning.clone(),
        });
    }
}

// Re-export Frame locally for push_children.
struct Frame<'a> {
    orig_id: &'a str,
    parent_kept_id: Option<String>,
    branch_id: String,
    branch_role: BranchRole,
    depth: u32,
    pending_reasoning: Vec<ReasoningEntry>,
}

#[allow(clippy::type_complexity)]
fn extract_content_and_attachments(
    content_type: &str,
    content_obj: Option<&Map<String, Value>>,
    meta: &Map<String, Value>,
    dat_map: &HashMap<String, IngestedDat>,
    asset_names: &HashMap<String, String>,
    chat_id: &str,
    node_id: &str,
) -> (
    String,
    Vec<ContentItem>,
    Vec<ArtifactBackfill>,
    usize,
    usize,
    usize,
) {
    let mut text_parts: Vec<String> = Vec::new();
    let mut attachments: Vec<ContentItem> = Vec::new();
    let mut seen_art_ids: HashSet<String> = HashSet::new();
    let mut seen_ext_ids: HashSet<String> = HashSet::new();
    let mut backfills: Vec<ArtifactBackfill> = Vec::new();
    let mut img_c = 0usize;
    let mut file_c = 0usize;
    let mut ext_c = 0usize;

    match content_type {
        "user_editable_context" => {
            if let Some(o) = content_obj {
                if let Some(p) = o.get("user_profile").and_then(Value::as_str)
                    && !p.trim().is_empty()
                {
                    text_parts.push(format!("[User Profile]\n{}", p.trim()));
                }
                if let Some(ins) = o.get("user_instructions").and_then(Value::as_str)
                    && !ins.trim().is_empty()
                {
                    text_parts.push(format!("[User Instructions]\n{}", ins.trim()));
                }
            }
        }
        _ => {
            if let Some(parts) = content_obj
                .and_then(|o| o.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(s) = part.as_str() {
                        if !s.is_empty() {
                            text_parts.push(s.to_string());
                        }
                        continue;
                    }
                    let Some(po) = part.as_object() else {
                        continue;
                    };
                    let pct = po
                        .get("content_type")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    match pct {
                        "image_asset_pointer" => {
                            let stem = extract_pointer_stem(po.get("asset_pointer").and_then(Value::as_str));
                            let w = po.get("width").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
                            let h = po.get("height").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
                            if let Some(ref s) = stem
                                && let Some(dat) = dat_map.get(s)
                            {
                                if seen_art_ids.insert(dat.artifact_id.clone()) {
                                    attachments.push(ContentItem::image_artifact(
                                        dat.artifact_id.clone(),
                                        dat.mime_type.clone(),
                                        w,
                                        h,
                                        Some(ImageDetail::Auto),
                                    ));
                                    img_c += 1;
                                    backfills.push(ArtifactBackfill {
                                        artifact_id: dat.artifact_id.clone(),
                                        width: w,
                                        height: h,
                                        source_chat_id: chat_id.to_string(),
                                        source_node_id: node_id.to_string(),
                                    });
                                }
                                seen_ext_ids.insert(s.clone());
                            } else {
                                if let Some(ref s) = stem {
                                    seen_ext_ids.insert(s.clone());
                                }
                                attachments.push(ContentItem::ExternalMediaPlaceholder {
                                    kind: pct.to_string(),
                                    external_id: stem,
                                    mime_type: po.get("mime_type").and_then(Value::as_str).map(str::to_string),
                                    name: None,
                                    byte_len: po.get("size_bytes").and_then(Value::as_u64),
                                    transcription: None,
                                });
                                ext_c += 1;
                            }
                        }
                        "audio_transcription" => {
                            let tr = po
                                .get("text")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            if let Some(ref t) = tr {
                                text_parts.push(format!("[语音转写] {t}"));
                            }
                            attachments.push(ContentItem::ExternalMediaPlaceholder {
                                kind: pct.to_string(),
                                external_id: po.get("decoding_id").and_then(Value::as_str).map(str::to_string),
                                mime_type: Some("text/plain".to_string()),
                                name: po.get("direction").and_then(Value::as_str).map(str::to_string),
                                byte_len: None,
                                transcription: tr,
                            });
                            ext_c += 1;
                        }
                        other => {
                            let stem = extract_pointer_stem(po.get("asset_pointer").and_then(Value::as_str));
                            if let Some(ref s) = stem
                                && let Some(dat) = dat_map.get(s)
                            {
                                if seen_art_ids.insert(dat.artifact_id.clone()) {
                                    attachments.push(ContentItem::file_artifact(
                                        dat.artifact_id.clone(),
                                        dat.mime_type.clone(),
                                        dat.original_name.clone(),
                                        Some(dat.byte_len),
                                    ));
                                    file_c += 1;
                                    backfills.push(ArtifactBackfill {
                                        artifact_id: dat.artifact_id.clone(),
                                        width: None,
                                        height: None,
                                        source_chat_id: chat_id.to_string(),
                                        source_node_id: node_id.to_string(),
                                    });
                                }
                                seen_ext_ids.insert(s.clone());
                            } else {
                                attachments.push(ContentItem::ExternalMediaPlaceholder {
                                    kind: other.to_string(),
                                    external_id: stem,
                                    mime_type: po
                                        .get("format")
                                        .and_then(Value::as_str)
                                        .map(|f| format!("audio/{f}"))
                                        .or_else(|| {
                                            po.get("mime_type")
                                                .and_then(Value::as_str)
                                                .map(str::to_string)
                                        }),
                                    name: None,
                                    byte_len: po.get("size_bytes").and_then(Value::as_u64),
                                    transcription: None,
                                });
                                ext_c += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    // Also resolve `metadata.attachments` (deduplicating against multimodal parts).
    if let Some(atts) = meta.get("attachments").and_then(Value::as_array) {
        for att in atts {
            let Some(ao) = att.as_object() else {
                continue;
            };
            let ext_id = ao.get("id").and_then(Value::as_str).map(str::to_string);
            if let Some(ref eid) = ext_id
                && seen_ext_ids.contains(eid)
            {
                continue;
            }
            let name = ao
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| ext_id.as_deref().and_then(|id| asset_names.get(id).cloned()));
            let w = ao.get("width").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
            let h = ao.get("height").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
            let matched = ext_id
                .as_deref()
                .and_then(|id| dat_map.get(id))
                .or_else(|| {
                    ao.get("library_file_id")
                        .and_then(Value::as_str)
                        .and_then(|id| dat_map.get(id))
                });
            if let Some(dat) = matched {
                if seen_art_ids.insert(dat.artifact_id.clone()) {
                    if dat.mime_type.starts_with("image/") {
                        attachments.push(ContentItem::image_artifact(
                            dat.artifact_id.clone(),
                            dat.mime_type.clone(),
                            w,
                            h,
                            Some(ImageDetail::Auto),
                        ));
                        img_c += 1;
                    } else {
                        attachments.push(ContentItem::file_artifact(
                            dat.artifact_id.clone(),
                            dat.mime_type.clone(),
                            name.or_else(|| dat.original_name.clone()),
                            Some(dat.byte_len),
                        ));
                        file_c += 1;
                    }
                    backfills.push(ArtifactBackfill {
                        artifact_id: dat.artifact_id.clone(),
                        width: w,
                        height: h,
                        source_chat_id: chat_id.to_string(),
                        source_node_id: node_id.to_string(),
                    });
                }
                if let Some(eid) = ext_id {
                    seen_ext_ids.insert(eid);
                }
            } else {
                attachments.push(ContentItem::ExternalMediaPlaceholder {
                    kind: "missing_attachment".to_string(),
                    external_id: ext_id,
                    mime_type: ao.get("mime_type").and_then(Value::as_str).map(str::to_string),
                    name,
                    byte_len: ao.get("size").and_then(Value::as_u64),
                    transcription: None,
                });
                ext_c += 1;
            }
        }
    }

    (
        text_parts.join("\n"),
        attachments,
        backfills,
        img_c,
        file_c,
        ext_c,
    )
}

fn extract_pointer_stem(pointer: Option<&str>) -> Option<String> {
    let raw = pointer?.trim();
    if raw.is_empty() {
        return None;
    }
    let after_scheme = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let stem = after_scheme.split('?').next().unwrap_or(after_scheme);
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

// ---------------------------------------------------------------------------
// Batched SQLite transactions
// ---------------------------------------------------------------------------

async fn insert_projects_batch(storage: &Storage, gizmo_ids: Vec<String>) -> StorageResult<()> {
    let now = now_epoch_ms();
    let policy_json = serde_json::to_string(&CapabilityPolicy::from_tier(PermissionTier::Restricted))?;
    storage
        .db()
        .write_tx(move |tx| {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO projects (
                    id, name, description, workspace_mode, workspace_path,
                    permission_tier, capability_policy_json, pinned, archived,
                    created_at_ms, updated_at_ms, external_source, external_id, project_kind
                 ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, 0, 0, ?7, ?7, ?8, ?9, 'chat')",
            )?;
            for gid in gizmo_ids {
                let short = gid.strip_prefix("g-p-").unwrap_or(&gid);
                let short_disp: String = short.chars().take(10).collect();
                stmt.execute(params![
                    project_id_for_openai(&gid),
                    format!("ChatGPT Project ({short_disp})"),
                    format!("Imported from OpenAI ChatGPT project {gid}"),
                    WorkspaceMode::None.as_str(),
                    permission_tier_to_str(PermissionTier::Restricted),
                    policy_json,
                    u64_to_i64(now),
                    OPENAI_SOURCE,
                    gid,
                ])?;
            }
            Ok(())
        })
        .await
}

async fn insert_artifact_meta_batch(
    storage: &Storage,
    rows: Vec<PendingDatMeta>,
) -> StorageResult<()> {
    storage
        .db()
        .write_tx(move |tx| {
            let mut stmt = tx.prepare(
                "INSERT INTO artifacts (
                    artifact_id, sha256, byte_len, kind, mime_type, original_name,
                    width, height, vision_caption, perceptual_hash, metadata_json,
                    created_at_ms, last_accessed_at_ms,
                    external_source, external_id, project_id, archived
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, NULL, ?7, ?8, ?8, ?9, ?10, ?11, 0)
                 ON CONFLICT(sha256) DO UPDATE SET
                    original_name = COALESCE(artifacts.original_name, excluded.original_name),
                    external_source = COALESCE(artifacts.external_source, excluded.external_source),
                    external_id = COALESCE(artifacts.external_id, excluded.external_id),
                    project_id = COALESCE(artifacts.project_id, excluded.project_id),
                    mime_type = CASE
                        WHEN artifacts.mime_type = 'application/octet-stream' THEN excluded.mime_type
                        ELSE artifacts.mime_type
                    END",
            )?;
            for r in rows {
                stmt.execute(params![
                    r.artifact_id,
                    r.sha256,
                    u64_to_i64(r.byte_len),
                    r.kind,
                    r.mime_type,
                    r.original_name,
                    r.metadata_json,
                    u64_to_i64(r.created_at_ms),
                    OPENAI_SOURCE,
                    r.stem,
                    r.project_id,
                ])?;
            }
            Ok(())
        })
        .await
}

async fn insert_conversations_batch(
    storage: &Storage,
    batch: Vec<PreparedConversation>,
) -> StorageResult<()> {
    let chats = storage.chats().clone();
    storage
        .db()
        .write_tx(move |tx| {
            let mut chat_stmt = tx.prepare(
                "INSERT OR IGNORE INTO chats (
                    id, project_id, title, title_locked, pinned, archived,
                    active_branch_id, active_leaf_node_id, memory_snapshot_version,
                    memory_snapshot_json, reasoning_effort, execution_tier,
                    created_at_ms, updated_at_ms, last_message_at_ms,
                    starred, do_not_remember, external_source, external_id, metadata_json
                 ) VALUES (
                    ?1, ?2, ?3, 1, ?4, ?5,
                    ?6, ?7, 0,
                    NULL, NULL, ?8,
                    ?9, ?10, ?11,
                    ?12, ?13, ?14, ?15, ?16
                 )",
            )?;
            let mut node_stmt = tx.prepare(
                "INSERT OR IGNORE INTO chat_nodes (
                    id, chat_id, parent_id, branch_id, branch_role, visibility,
                    revert_group_id, dream_state, depth, seq, role,
                    content_text, preview_text, reasoning_text,
                    attachments_json, annotations_json, reactions_json,
                    tool_calls_json, usage_json, metadata_json, created_at_ms,
                    external_id
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    NULL, ?7, ?8, ?9, ?10,
                    ?11, ?12, NULL,
                    ?13, ?14, ?15,
                    '[]', NULL, ?16, ?17,
                    ?18
                 )",
            )?;
            let mut blob_stmt = tx.prepare(
                "INSERT INTO artifacts (
                    artifact_id, sha256, byte_len, kind, mime_type, original_name,
                    width, height, vision_caption, perceptual_hash, metadata_json,
                    created_at_ms, last_accessed_at_ms,
                    external_source, source_chat_id, source_node_id, archived
                 ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL, NULL, NULL, ?6, ?7, ?7, ?8, ?9, ?10, 0)
                 ON CONFLICT(sha256) DO NOTHING",
            )?;
            let mut backfill_stmt = tx.prepare(
                "UPDATE artifacts SET
                    width = COALESCE(width, ?2),
                    height = COALESCE(height, ?3),
                    source_chat_id = COALESCE(source_chat_id, ?4),
                    source_node_id = COALESCE(source_node_id, ?5)
                 WHERE artifact_id = ?1",
            )?;

            for conv in batch {
                chats.ensure_persistent_id(&conv.chat_id)?;
                let inserted = chat_stmt.execute(params![
                    conv.chat_id,
                    conv.project_id,
                    conv.title,
                    i64::from(conv.pinned),
                    i64::from(conv.archived),
                    conv.active_branch_id,
                    conv.active_leaf_node_id,
                    execution_tier_to_str(OrchestrationProfileKind::Standard),
                    u64_to_i64(conv.created_at_ms),
                    u64_to_i64(conv.updated_at_ms),
                    u64_to_i64(conv.last_message_at_ms),
                    i64::from(conv.starred),
                    i64::from(conv.do_not_remember),
                    OPENAI_SOURCE,
                    conv.external_id,
                    conv.metadata_json,
                ])?;
                if inserted == 0 {
                    continue;
                }

                for node in conv.nodes {
                    let attachments_json = serde_json::to_string(&node.attachments)?;
                    let annotations_json = serde_json::to_string(&node.annotations)?;
                    let reactions_json = serde_json::to_string(&node.reactions)?;
                    let metadata_json = serde_json::to_string(&Value::Object(node.metadata))?;
                    node_stmt.execute(params![
                        node.id,
                        conv.chat_id,
                        node.parent_id,
                        node.branch_id,
                        node.branch_role.as_str(),
                        NodeVisibility::Visible.as_str(),
                        node.dream_state.as_str(),
                        i64::from(node.depth),
                        u64_to_i64(node.seq),
                        node.role.as_str(),
                        node.content_text,
                        node.preview_text,
                        attachments_json,
                        annotations_json,
                        reactions_json,
                        metadata_json,
                        u64_to_i64(node.created_at_ms),
                        node.external_id,
                    ])?;

                    if matches!(node.role, ChatRole::User | ChatRole::Assistant)
                        && !node.content_text.trim().is_empty()
                    {
                        upsert_fts_document(
                            tx,
                            RecallEntityKind::ChatNode.as_str(),
                            &node.id,
                            &conv.chat_id,
                            node.role.as_str(),
                            &node.preview_text,
                            &node.content_text,
                        )?;
                    }
                }

                for b in conv.blob_rows {
                    blob_stmt.execute(params![
                        b.artifact_id,
                        b.sha256,
                        u64_to_i64(b.byte_len),
                        b.kind,
                        b.mime_type,
                        b.metadata_json,
                        u64_to_i64(b.created_at_ms),
                        OPENAI_SOURCE,
                        b.source_chat_id,
                        b.source_node_id,
                    ])?;
                }

                for bf in conv.backfills {
                    backfill_stmt.execute(params![
                        bf.artifact_id,
                        bf.width.map(i64::from),
                        bf.height.map(i64::from),
                        bf.source_chat_id,
                        bf.source_node_id,
                    ])?;
                }
            }
            Ok(())
        })
        .await
}
