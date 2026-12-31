//! Rune-free application state.
//!
//! Loading flags, selections, drafts and cursors all live here; the view layer
//! reads them and turns them into elements.

use std::collections::{BTreeMap, HashSet, VecDeque};

use serde_json::Value;

use crate::api::Client;
use crate::api::error::ConnectionIssue;
use crate::api::dto::{
    ApprovalResolution, CapabilitiesResponse, Chat, ChatNode, ChatOutlineItem, ChatTreeView,
    DesktopLeaseState, DreamConfigResponse, DreamRun, DreamRunStatus, HealthResponse,
    InlineAnnotation, MemoryEntry, MemoryLayer, MemoryMeshEdge, MemoryStatus, ModelBinding,
    ModelProviderKind, ModelProviderView, OrchestrationProfileKind, PendingApprovalView,
    PermissionTier, Project, ProjectMemory,
    ProviderTestResult, ReasoningEffort, RecallHit, ThinkingThread, ThinkingThreadEntry,
    TokenUsage, WorkRecord,
};

/// How the UI should treat the next commit after a state mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiHint {
    #[default]
    None,
    /// Snap instead of animating (first paint, bulk loads, tab switches).
    Instant,
    Animated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnPhase {
    #[default]
    Idle,
    Connecting,
    Ready,
    Offline,
    Unauthorized,
}

#[derive(Debug, Clone, Default)]
pub struct Connection {
    pub phase: ConnPhase,
    /// Local generation of the discovered endpoint and credential. A
    /// matching event epoch alone cannot authorize reuse of a POST key.
    pub(crate) daemon_generation: u64,
    pub base_url: Option<String>,
    pub daemon_version: Option<String>,
    pub last_error: Option<ConnectionIssue>,
    /// Highest `seq` the daemon told us about (`health.latest_event_seq`,
    /// `resync_required.latest_seq`).
    pub latest_seq: u64,
    /// Highest `seq` read off the wire.
    pub received_seq: u64,
    /// Highest `seq` actually merged into state. Resume always starts here.
    pub applied_seq: u64,
    /// Distinguishes a real applied cursor of 0 from no cursor on first connect.
    pub has_applied_cursor: bool,
    /// The epoch and cursor are committed together. A response header alone
    /// never reassigns the previously applied sequence to a new daemon.
    pub applied_epoch: Option<String>,
    pub stream_epoch: Option<String>,
    /// Set when `resync_required` asks for a snapshot re-fetch; holds `latest_seq`.
    pub resync_pending: Option<u64>,
    /// Recovery callbacks from older resync attempts are ignored by generation.
    pub resync_generation: u64,
    pub resync_in_flight: bool,
    /// Transport failure may indicate a new port or token in daemon.json.
    pub resync_rediscover: bool,
    /// REST bootstrap starts only after a subscription has been acknowledged.
    pub bootstrap_pending: bool,
    /// A just-installed recovery group already covers global controls and
    /// this Work selection. Consume the marker on the next successful open.
    pub recovered_work_selection: Option<u64>,
    pub resync_attempts: u32,
    /// Wall-clock time of the next snapshot retry; 0 = retry immediately.
    pub resync_retry_at_ms: u64,
    /// Last committed recovery without a subsequent applied increment.
    /// The head may advance even while every reconnect needs recovery.
    pub last_resync_seq: Option<u64>,
    pub connect_in_flight: bool,
    pub reconnect_attempts: u32,
    /// Wall-clock time of the next reconnect attempt; 0 = not scheduled.
    pub reconnect_at_ms: u64,
    pub stream_generation: u64,
}

impl Connection {
    pub fn epoch_changed(&self) -> bool {
        matches!((&self.applied_epoch, &self.stream_epoch), (Some(old), Some(new)) if old != new)
    }

    /// A legacy, positive cursor cannot identify its old event bus. Only
    /// discard transients after an actual resync, not a header-only open.
    pub fn resync_replaces_transients(&self) -> bool {
        self.epoch_changed()
            || (self.resync_pending.is_some()
                && self.has_applied_cursor
                && self.applied_seq > 0
                && (self.applied_epoch.is_none() || self.stream_epoch.is_none()))
    }

    pub fn commit_epoch(&mut self) {
        if self.stream_epoch != self.applied_epoch {
            self.applied_epoch.clone_from(&self.stream_epoch);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(all(debug_assertions, feature = "dev-reload"), derive(serde::Serialize, serde::Deserialize))]
pub enum Screen {
    #[default]
    Chat,
    Work,
    Library,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(all(debug_assertions, feature = "dev-reload"), derive(serde::Serialize, serde::Deserialize))]
pub enum SettingsTab {
    #[default]
    General,
    Models,
    Memory,
    Shortcuts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(all(debug_assertions, feature = "dev-reload"), derive(serde::Serialize, serde::Deserialize))]
pub enum RightTab {
    #[default]
    Work,
    Diff,
    Approvals,
    Editor,
    Canvas,
}

#[derive(Debug, Clone, Default)]
pub struct Nav {
    pub screen: Screen,
    pub settings_tab: SettingsTab,
    pub temporary: bool,
    pub temporary_serial: u64,
    pub temporary_reference_memory: bool,
    /// Chat selection remains bound while Work is on stage.
    pub work_project_id: Option<String>,
    pub chat_next_after: Option<String>,
    pub chat_legacy_partial: bool,
    pub project_id: Option<String>,
    /// When `project_id` is `None`, distinguishes "无项目" from "全部".
    pub unassigned_only: bool,
    /// When `true`, the Work panel lists all Works in the selected project
    /// (or globally if no project is selected), including standalone L2 Works.
    pub work_scope_project_only: bool,
    /// Include archived projects and chats in sidebar lists.
    pub include_archived: bool,
    pub chats_loading: bool,
    pub projects_loading: bool,
    pub chats_error: Option<String>,
    pub projects_error: Option<String>,
    pub right_tab: RightTab,
}

impl Nav {
    pub fn work_project(&self) -> &Option<String> {
        if self.work_scope_project_only { &self.work_project_id } else { &None }
    }

    pub fn sidebar_project(&self) -> Option<&str> {
        if self.screen == Screen::Work { self.work_project().as_deref() } else { self.project_id.as_deref() }
    }

    pub fn project_kind(&self) -> crate::api::dto::ProjectKind {
        if self.screen == Screen::Work {
            crate::api::dto::ProjectKind::Work
        } else {
            crate::api::dto::ProjectKind::Chat
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct PanelWidths {
    pub tasks: Option<u16>,
    pub task_detail: Option<u16>,
    pub approvals: Option<u16>,
    pub diff: Option<u16>,
    pub editor: Option<u16>,
    pub canvas: Option<u16>,
}

/// Device defaults only. OS overrides, navigation, conversation IDs and
/// draft contents never enter the preference file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct DisplayPreferences {
    pub appearance: Appearance,
    pub reply_size: ReplySize,
    pub reduce_motion: bool,
    pub reduce_transparency: bool,
    #[serde(default = "default_true")]
    pub auto_normalize_period: bool,
    /// Logical pixels. None keeps the default width, including legacy files.
    pub sidebar_width: Option<u16>,
    /// The previous shared width is expanded into individual preferences on first edit.
    pub right_panel_width: Option<u16>,
    pub right_panel_widths: PanelWidths,
    /// True when the docked inspector sits between the sidebar and the conversation stage.
    pub panel_swapped: bool,
    pub send_key: SendKey,
    pub token_display: TokenDisplay,
    /// Last explicit reasoning effort chosen by the user in Chat.
    /// Saved explicitly as `null` when reset so merged device prefs clear old values.
    pub chat_reasoning_effort: Option<crate::api::dto::ReasoningEffort>,
    /// Last explicit user choices, shared with Chat's spawn_work defaults.
    /// Never persist an effective project ceiling or a historical task here.
    pub work_execution_tier: OrchestrationProfileKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_permission_tier: Option<PermissionTier>,
    // Save null explicitly when returning to automatic mode. The device
    // preference writer merges fields and would otherwise retain old values.
    pub work_fixed_execution_tier: Option<OrchestrationProfileKind>,
    pub work_fixed_permission_tier: Option<PermissionTier>,
    /// Max simultaneous workflow subagents (1..=256). `None` keeps CPU-derived default.
    /// Saved explicitly as `null` when reset to automatic.
    pub work_max_concurrent_agents: Option<u16>,
    /// True when the local value has not yet been acknowledged by the daemon.
    /// Always serialized explicitly so `false` clears a prior `true` in merged prefs.
    #[serde(default)]
    pub work_max_concurrent_agents_pending_sync: bool,
    #[serde(default)]
    pub library_storage_policy: crate::api::dto::StoragePolicy,
    /// True when the local library storage policy has not yet been acknowledged by the daemon.
    #[serde(default)]
    pub library_storage_policy_pending_sync: bool,
}

impl Default for DisplayPreferences {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            reply_size: ReplySize::default(),
            reduce_motion: false,
            reduce_transparency: false,
            auto_normalize_period: true,
            sidebar_width: None,
            right_panel_width: None,
            right_panel_widths: PanelWidths::default(),
            panel_swapped: false,
            send_key: SendKey::default(),
            token_display: TokenDisplay::default(),
            chat_reasoning_effort: None,
            work_execution_tier: OrchestrationProfileKind::default(),
            work_permission_tier: None,
            work_fixed_execution_tier: None,
            work_fixed_permission_tier: None,
            work_max_concurrent_agents: None,
            work_max_concurrent_agents_pending_sync: false,
            library_storage_policy: crate::api::dto::StoragePolicy::default(),
            library_storage_policy_pending_sync: false,
        }
    }
}

impl DisplayPreferences {
    pub(crate) fn panel_widths(&self) -> PanelWidths {
        if let Some(width) = self.right_panel_width
            && self.right_panel_widths == PanelWidths::default()
        {
            let width = Some(width);
            PanelWidths {
                tasks: width,
                task_detail: width,
                approvals: width,
                diff: width,
                editor: width,
                canvas: width,
            }
        } else {
            self.right_panel_widths
        }
    }

    pub(crate) fn reset_panel_widths(&mut self) -> bool {
        let changed = self.panel_widths() != PanelWidths::default() || self.panel_swapped;
        self.right_panel_width = None;
        self.right_panel_widths = PanelWidths::default();
        self.panel_swapped = false;
        changed
    }

    /// Only defaults for new drafts may fall back. Historical tasks keep their
    /// real tier, and an explicit request for a locked tier must be rejected.
    pub(crate) fn new_work_tier(tier: OrchestrationProfileKind) -> OrchestrationProfileKind {
        match tier {
            OrchestrationProfileKind::Pro => OrchestrationProfileKind::Standard,
            available => available,
        }
    }

    pub(crate) fn available_work_modes(mut self) -> Self {
        self.work_execution_tier = Self::new_work_tier(self.work_execution_tier);
        self.work_fixed_execution_tier = self.work_fixed_execution_tier.map(Self::new_work_tier);
        self
    }

    pub fn work_permission(self) -> PermissionTier {
        self.work_fixed_permission_tier.or(self.work_permission_tier).unwrap_or(PermissionTier::FullAccess)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SendKey {
    Enter,
    #[default]
    CtrlEnter,
}

impl SendKey {
    pub fn enter_newline(self) -> bool {
        self == Self::CtrlEnter
    }

    pub fn shortcut(self) -> &'static str {
        match self {
            Self::Enter => "Enter",
            Self::CtrlEnter => "Ctrl + Enter",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenDisplay {
    #[default]
    Total,
    Output,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplySize {
    Small,
    #[default]
    Normal,
    Large,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    Soft,
    Vivid,
    White,
}

/// Desktop-local preferences. There is no approved daemon settings-key
/// registry yet, so nothing here is written to `PUT /v1/settings`.
#[derive(Debug, Clone, Default)]
pub struct Prefs {
    pub display: DisplayPreferences,
    /// Per-model remembered Chat reasoning efforts (`"{provider_id}::{model_id}"`).
    /// Stored separately so `DisplayPreferences` stays `Copy`.
    pub chat_reasoning_effort_by_model:
        std::collections::BTreeMap<String, crate::api::dto::ReasoningEffort>,
    pub display_loading: bool,
    pub display_saving: Option<DisplayPreferences>,
    pub display_unsaved: bool,
    pub effort_memory_unsaved: bool,
    pub sidebar_collapsed: bool,
    pub right_collapsed: bool,
    pub compress_collapsed: bool,
    /// Layout test fixtures only. Real disclosures own their expansion state.
    #[cfg(test)]
    pub expanded_thinking: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryAction {
    More,
    Rename,
    ConfirmDelete,
}

#[derive(Debug, Clone, Default)]
pub struct LibraryState {
    pub items: Vec<crate::api::dto::ArtifactMetadata>,
    pub entries: Vec<crate::api::dto::LibraryEntry>,
    pub usage: Option<crate::api::dto::LibraryStorageUsage>,
    pub loading: bool,
    pub loading_more: bool,
    pub gc_running: bool,
    pub error: Option<String>,
    pub next_before_ts_ms: Option<u64>,
    pub next_before_id: Option<String>,
    pub category: crate::api::dto::ArtifactCategory,
    pub only_archived: bool,
    pub query: String,
    pub generation: u64,
    pub updating: HashSet<String>,
    pub action: Option<(String, LibraryAction)>,
    pub usage_open: bool,
}

/// Chronological segment inside a streaming or stopped assistant turn.
/// Text ranges index UTF-8 bytes of `message`; tool ranges index `tool_calls`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveSegment {
    Text {
        start: usize,
        end: usize,
        finalized: bool,
        role: openo1_protocol::TimelineTextRole,
    },
    Tools {
        start: usize,
        end: usize,
    },
}

#[derive(Debug, Clone, Default)]
pub struct LiveTurn {
    pub turn_id: Option<String>,
    /// A nonempty final answer was received. Disconnection and abort also
    /// stop streaming, but neither can turn partial text into a final answer.
    pub final_reply: bool,
    pub model: Option<String>,
    pub message: String,
    pub reasoning: super::thinking::Reasoning,
    pub step_has_reasoning_delta: bool,
    pub tool_calls: Vec<ToolCallView>,
    pub segments: Vec<LiveSegment>,
    pub usage: TokenUsage,
    pub active: bool,
    /// Only set when we observed the real `TurnStarted` event locally.
    pub started_at: Option<std::time::Instant>,
    /// Monotonic elapsed milliseconds captured when `TurnComplete` arrives.
    pub elapsed_ms: Option<u64>,
}

/// A local, incomplete answer. Keep only already-broadcast text, including
/// public reasoning deltas, and receipts for this branch until the next turn.
#[derive(Debug, Clone)]
pub struct StoppedReply {
    pub turn_id: String,
    pub reason: crate::api::dto::TurnAbortReason,
    pub message: String,
    pub reasoning: super::thinking::Reasoning,
    pub tool_calls: Vec<ToolCallView>,
    pub segments: Vec<LiveSegment>,
}

pub fn abort_reason_label(reason: crate::api::dto::TurnAbortReason) -> &'static str {
    use crate::api::dto::TurnAbortReason::*;
    match reason {
        Interrupted => "已停止生成",
        GoalBlocked => "目标遇到阻碍，等待补充信息或处理依赖",
        GoalStalled => "目标暂时没有新进展，已暂停执行",
        MaxTurnsReached => "生成已停止，已达到回合上限",
        BudgetExhausted => "生成已停止，预算已用尽",
        VerificationFailed => "生成失败，未通过验证",
        Denied => "生成已停止，请求未获批准",
        Error => "生成失败，执行时发生错误",
    }
}

impl StoppedReply {
    pub fn label(&self) -> &'static str {
        abort_reason_label(self.reason)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolCallView {
    pub call_id: String,
    pub tool_name: String,
    pub arguments_preview: String,
    pub output_preview: Option<String>,
    pub display_meta: Option<Box<Value>>,
    pub success: Option<bool>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatView {
    /// Changes even when switching A → B → A or reselecting the same chat.
    pub generation: u64,
    /// Advances when the visible page's immutable message bodies are replaced.
    pub page_revision: u64,
    pub window_generation: u64,
    pub context_generation: u64,
    /// Lifecycle events can arrive before the HTTP acceptance response.
    pub turn_generation: u64,
    pub chat_id: Option<String>,
    pub branch_id: Option<String>,
    pub nodes: Vec<ChatNode>,
    pub total_in_lineage: u32,
    pub has_more_before: bool,
    pub has_more_after: bool,
    pub outline: Vec<ChatOutlineItem>,
    pub outline_revision: u64,
    pub tree: Option<ChatTreeView>,
    pub tree_generation: u64,
    pub context_stats: Option<crate::api::dto::ChatContextStats>,
    pub compacting: bool,
    branch_index: super::branches::BranchIndex,
    pub live: Option<LiveTurn>,
    pub stopped: Option<StoppedReply>,
    pub interrupted_turn: Option<crate::api::dto::ChatTurnRecord>,
    /// Keep disclosure state through the live → persisted handoff, only in
    /// the current chat and branch.
    pub expanded_tool_calls: HashSet<String>,
    /// Turn-local page of a long, expanded activity list. No calls are discarded.
    pub tool_pages: BTreeMap<String, usize>,
    // A tree GET may see a later turn before its TurnStarted is consumed.
    // An unsequenced ID is an activity hint only, never a delta owner.
    pub(super) provisional_turn: bool,
    /// Snapshot is stale; the adapter re-fetches the node window.
    pub stale: bool,
    pub loading: bool,
    pub error: Option<String>,
    /// Semantic scroll request, mapped to Rune by the UI adapter.
    pub scroll_to_node: Option<String>,
    /// Transient display data for assistant nodes in this branch only.
    pub recent_reasoning: super::thinking::RecentReasoning,
    /// L3 child-Work reports addressed to this chat (`work_notification`).
    pub inbox: ReportInbox,
}

/// One verified page of work reports. Cursors are IDs, not offsets, so new
/// arrivals cannot displace a report the user is reading on an older page.
#[derive(Debug, Clone, Default)]
pub struct ReportInbox {
    pub notes: Vec<InboxNote>,
    pub next: Option<String>,
    pub previous: Vec<Option<String>>,
    pub cursor: Option<String>,
    pub refresh: bool,
    pub error: Option<String>,
    pub pending: Option<u64>,
    pub source: Option<(u64, u64, u64)>,
    pub hidden: bool,
}

impl ReportInbox {
    pub fn invalidate(&mut self) {
        self.refresh = true;
        self.error = None;
    }
}

/// A child Work reporting back to its parent chat.
#[derive(Debug, Clone)]
pub struct InboxNote {
    pub id: String,
    pub work_id: String,
    pub status: &'static str,
    pub summary: String,
    pub at_ms: u64,
}

impl ChatView {
    pub fn select(&mut self, chat_id: Option<String>, branch_id: Option<String>) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            chat_id,
            branch_id,
            ..Self::default()
        };
    }

    pub fn switch_branch(&mut self, branch_id: String) {
        if self.branch_id.as_ref() != Some(&branch_id) {
            self.select(self.chat_id.clone(), Some(branch_id));
        } else {
            // Reverting a node can shrink the visible lineage in the same branch.
            self.inbox = ReportInbox::default();
        }
        self.stale = true;
    }

    pub fn node(&self, id: &str) -> Option<&ChatNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn replace_outline(&mut self, items: Vec<ChatOutlineItem>) {
        self.outline = items;
        self.outline_revision = self.outline_revision.wrapping_add(1);
    }

    pub fn replace_tree(&mut self, snapshot: super::branches::IndexedTree) {
        self.tree_generation = self.context_generation;
        if let Some(stats) = snapshot.tree.context_stats.clone() {
            self.context_stats = Some(stats);
        }
        self.tree = Some(snapshot.tree);
        self.branch_index = snapshot.index;
    }

    pub fn forget_live(&mut self) {
        self.stopped = None;
        let provisional = std::mem::take(&mut self.provisional_turn);
        if let Some(live) = self.live.take()
            && !provisional
            && let Some(turn) = live.turn_id
        {
            self.recent_reasoning.remember(turn, live.reasoning, live.active);
        }
    }

    pub fn clear_transient_turns(&mut self) {
        self.live = None;
        self.stopped = None;
        self.expanded_tool_calls.clear();
        self.tool_pages.clear();
        self.provisional_turn = false;
        self.recent_reasoning = Default::default();
        self.turn_generation = self.turn_generation.wrapping_add(1);
    }

    pub fn mark_stream_interrupted(&mut self) {
        if let Some(live) = self.live.as_mut().filter(|live| live.active) {
            live.reasoning.incomplete = true;
        }
        // A window can observe the final node before its SSE terminal.
        self.recent_reasoning.mark_interrupted();
    }

    pub fn toggle_reasoning(&mut self, turn: Option<&str>) {
        let value = if let Some(live) = self.live.as_mut()
            && live.turn_id.as_deref() == turn
        {
            Some(&mut live.reasoning)
        } else if let Some(stopped) = self.stopped.as_mut()
            && Some(stopped.turn_id.as_str()) == turn
        {
            Some(&mut stopped.reasoning)
        } else {
            turn.and_then(|id| self.recent_reasoning.get_mut(id))
        };
        if let Some(value) = value {
            value.expanded = !value.expanded;
        }
    }

    pub fn contains_reply(&self, turn: &str) -> bool {
        self.nodes.iter().any(|n| n.role == crate::api::dto::ChatRole::Assistant
            && n.metadata.get("turn_id").and_then(|t| t.as_str()) == Some(turn))
    }

    /// An ordinary tree refresh cannot assign an already received anonymous
    /// tail to the turn it happens to observe. Wait for its lifecycle event.
    pub fn reconcile_stream(&mut self, current: Option<&str>) {
        if self.live.as_ref().is_some_and(|live| live.active && live.turn_id.is_none()) {
            return;
        }
        self.reconcile_recovery(current, None, 0);
    }

    /// The tree can be newer than the recovery cut. Only a start at or
    /// before that cut proves which turn owns the following anonymous deltas.
    pub fn reconcile_recovery(&mut self, current: Option<&str>, start_seq: Option<u64>, latest: u64) {
        // A refresh scheduled by an abort often sees an idle tree, and an
        // older in-flight GET can still name that same turn as streaming.
        if let Some(stopped) = &self.stopped
            && current.is_none_or(|id| id == stopped.turn_id)
        {
            return;
        }
        let start = start_seq.filter(|seq| *seq != 0);
        if let Some(future) = current
            && start.is_some_and(|seq| seq > latest)
        {
            // The matching TurnStarted is still in the live queue. There
            // may be another turn's deltas and terminal event ahead of it.
            // An early HTTP acceptance for the future ID has no prefix yet.
            // Caching it would let the older terminal seal the future turn.
            if self.live.as_ref().is_some_and(|live| {
                live.active && live.turn_id.as_deref() == Some(future)
            }) {
                self.provisional_turn = true;
            }
            self.forget_live();
            self.turn_generation = self.turn_generation.wrapping_add(1);
            return;
        }
        if let Some(live) = self.live.as_mut() {
            // A completed answer can precede the window that replaces it.
            if live.final_reply && current.is_none_or(|id| live.turn_id.as_deref() == Some(id)) {
                return;
            }
            if current.is_some() && live.active && live.turn_id.as_deref() == current {
                self.provisional_turn &= start.is_none();
                live.reasoning.incomplete = true;
                return;
            }
        }
        self.forget_live();
        // The window can complete ahead of an older tree GET.
        let current = current.filter(|id| !self.contains_reply(id) && !self.recent_reasoning.is_final(id));
        self.provisional_turn = current.is_some() && start.is_none();
        self.live = current.map(|id| LiveTurn {
            active: true,
            turn_id: Some(id.to_owned()),
            reasoning: super::thinking::Reasoning::interrupted(),
            ..Default::default()
        });
        self.turn_generation = self.turn_generation.wrapping_add(1);
    }

    pub fn sibling_branches(&self, node_id: &str) -> Option<super::branches::SiblingBranches<'_>> {
        self.branch_index.siblings(self.tree.as_ref()?, node_id)
    }
}

#[derive(Debug, Clone)]
pub struct AttachmentDraft {
    /// Local identity is independent of path, filename and content hash.
    pub draft_id: u64,
    /// `None` until the upload returns an artifact id.
    pub artifact_id: Option<String>,
    /// Temporary chats send local text with the message, never via the shared artifact store.
    pub inline_text: Option<std::sync::Arc<str>>,
    pub name: String,
    pub mime: String,
    pub byte_len: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub uploading: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Composer {
    pub annotations: Vec<InlineAnnotation>,
    pub attachments: Vec<AttachmentDraft>,
    pub effort: Option<ReasoningEffort>,
    // Idle and parked drafts pay only a pointer for the in-flight request.
    pub sending: Option<Box<Sending>>,
    pub branch_from: Option<String>,
    pub retry: Option<RetrySend>,
    pub error: Option<String>,
}

/// The request can be parked while the original HTTP worker is still running.
#[derive(Debug, Clone)]
pub struct Sending {
    pub key: (String, ChatWrite),
    pub operation: u64,
    pub attempt: RetrySend,
}

#[derive(Debug, Clone)]
pub struct RetrySend {
    pub key: String,
    pub replay: super::replay::Replay,
    pub parent: Option<String>,
    pub request: std::sync::Arc<crate::api::dto::SendMessageRequest>,
}

#[derive(Debug, Default)]
pub struct SavedDraft {
    pub content: String,
    pub composer: Composer,
}

pub use crate::app::work::WorkView;

#[derive(Debug, Clone, Default)]
pub struct MemoryView {
    pub dream_runs_stale: bool,
    pub dream_data_stale: bool,
    pub entries: Vec<MemoryEntry>,
    pub layer: Option<MemoryLayer>,
    pub status: Option<MemoryStatus>,
    pub mesh: Vec<MemoryMeshEdge>,
    pub threads: Vec<ThinkingThread>,
    pub thread_entries: BTreeMap<String, Vec<ThinkingThreadEntry>>,
    pub selected_thread: Option<String>,
    pub dream_config: Option<DreamConfigResponse>,
    pub dream_runs: Vec<DreamRun>,
    pub recall_hits: Vec<RecallHit>,
    pub recall_loading: bool,
    pub recall_searched: bool,
    pub recall_error: Option<String>,
    pub project_memories: Vec<ProjectMemory>,
    pub project_memories_loading: bool,
    pub project_memories_error: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ModelsView {
    pub provider_write_pending: bool,
    pub providers_ready: bool,
    pub bindings_ready: bool,
    pub providers: Vec<ModelProviderView>,
    pub bindings: Vec<ModelBinding>,
    pub resolved_bindings: Vec<crate::api::dto::ResolvedBindingInfo>,
    pub settings: BTreeMap<String, Value>,
    pub test_results: BTreeMap<String, ProviderTestResult>,
    pub loading: bool,
    pub error: Option<String>,
}

impl ModelsView {
    /// Only an authoritative provider list can rule out the daemon's
    /// single-provider fallback. An absent role binding is not a blocker.
    pub fn needs_llm(&self) -> bool {
        self.providers_ready
            && !self.loading
            && !self.provider_write_pending
            && self.error.is_none()
            && !self.providers.iter().any(|p| p.enabled && p.kind == ModelProviderKind::Llm)
    }

    pub fn submission_blocker(&self) -> Option<&'static str> {
        if self.loading {
            Some("正在读取模型，请稍候")
        } else if self.provider_write_pending {
            Some("正在保存模型，请稍候")
        } else if self.needs_llm() {
            Some("请先添加或启用语言模型，草稿已保留")
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChatWrite {
    Tree,
    Meta,
    Reaction(String),
    Interrupt(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingWrite {
    pub operation: u64,
    pub stream: u64,
    pub resync: u64,
}

impl PendingWrite {
    pub fn current(self, conn: &Connection) -> bool {
        self.stream == conn.stream_generation && self.resync == conn.resync_generation
    }
}

/// A blocking POST can outlive its SSE connection. Keep a physical lock until
/// the callback arrives, independently of which UI generation can apply it.
/// A freshly discovered daemon has a different token even on a reused port.
#[derive(Debug, Clone)]
pub(crate) struct DaemonIdentity {
    client: Option<Client>,
    epoch: Option<String>,
    generation: u64,
}

impl DaemonIdentity {
    pub(crate) fn capture(app: &AppState) -> Self {
        Self {
            client: app.client.clone(),
            epoch: app.conn.stream_epoch.clone().or_else(|| app.conn.applied_epoch.clone()),
            generation: app.conn.daemon_generation,
        }
    }

    pub(crate) fn same_daemon(&self, app: &AppState) -> bool {
        if self.generation != app.conn.daemon_generation {
            return false;
        }
        let same_endpoint = match (&self.client, app.client.as_ref().or(app.disconnected_client.as_ref())) {
            (Some(sent), Some(current)) => sent.same_daemon(current),
            (None, None) => true,
            _ => false,
        };
        let epoch = app.conn.stream_epoch.as_ref().or(app.conn.applied_epoch.as_ref());
        same_endpoint && self.epoch.as_ref().zip(epoch).is_none_or(|(old, new)| old == new)
    }
}

/// Sends and forks use the same per-chat Tree slot as edit, revert and undo.
/// Switching views or restarting SSE cannot cancel a blocking HTTP worker.
#[derive(Debug)]
pub(crate) struct ChatRequest {
    pub(crate) pending: PendingWrite,
    pub(crate) daemon: DaemonIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertGroup {
    pub id: String,
    pub count: u64,
    pub cancelled_count: usize,
}

/// Park the original request with its editor, even when a branch changes.
#[derive(Clone, Debug)]
pub struct RetryEdit {
    pub pending: PendingWrite,
    pub replay: super::replay::Replay,
    /// A reopened editor owns its text even after it has been parked again.
    pub reopened: bool,
    pub key: String,
    pub request: std::sync::Arc<crate::api::dto::EditNodeRequest>,
}

#[derive(Debug, Default)]
pub struct AppState {
    pub client: Option<Client>,
    /// For comparing receipts only. A failed discovery disables dispatch
    /// without erasing the identity of the last authenticated daemon.
    pub(super) disconnected_client: Option<Client>,
    pub conn: Connection,
    pub health: Option<HealthResponse>,
    pub capabilities: Option<CapabilitiesResponse>,
    pub projects: Vec<Project>,
    pub chats: Vec<Chat>,
    pub approvals: Vec<PendingApprovalView>,
    pub resolved_approvals: Vec<ApprovalResolution>,
    pub lease: DesktopLeaseState,
    pub chat: ChatView,
    /// Tree receipts and undo groups outlive ChatView (selection and SSE branch changes).
    pub(crate) chat_writes: BTreeMap<(String, ChatWrite), ChatRequest>,
    pub(crate) project_writes: BTreeMap<String, ChatRequest>,
    pub revert_groups: BTreeMap<String, Vec<RevertGroup>>,
    pub edit_retries: BTreeMap<(String, String, String), RetryEdit>,
    pub composer: Composer,
    pub draft_owner: Option<(String, String)>,
    pub saved_drafts: BTreeMap<(String, String), SavedDraft>,
    pub saved_edits: BTreeMap<(String, String, String), String>,
    /// Work attachments belong to their project and optional parent chat.
    pub work_attachments: BTreeMap<(Option<String>, Option<String>), Vec<AttachmentDraft>>,
    pub upload_queue: VecDeque<(u64, std::path::PathBuf)>,
    pub uploads_in_flight: usize,
    pub project_list_generation: u64,
    pub chat_list_generation: u64,
    pub create_generation: u64,
    pub approvals_generation: u64,
    /// Monotonic hint bumped when a potentially disk-mutating tool finishes or a turn completes.
    pub disk_change_epoch: u64,
    pub approvals_stale: bool,
    pub approval_list_in_flight: bool,
    pub(super) approval_read: super::approvals::ApprovalRead,
    pub approval_list_failed: bool,
    pub(super) approval_retry: Option<super::approvals::ApprovalRetry>,
    pub approval_writes: BTreeMap<String, super::approvals::ApprovalWrite>,
    pub lease_generation: u64,
    pub lease_operation: u64,
    pub lease_read_generation: u64,
    pub lease_stale: bool,
    pub works: WorkView,
    pub library: LibraryState,
    pub memory: MemoryView,
    pub models: ModelsView,
    pub panel_requests: super::panels::PanelRequests,
    pub(crate) displays: super::show_in_panel::Inbox,
    pub openui: super::openui::OpenUiAppState,
    pub nav: Nav,
    pub prefs: Prefs,
    pub banner: Option<String>,
    pub toasts: Vec<Toast>,
    pub reset_pending: bool,
    pub capture_pending: bool,
    pub(crate) create_project_pending: Option<ChatRequest>,
    /// Layout test fixtures never mix with real daemon state.
    #[cfg(test)]
    pub preview: Option<Preview>,
    idem_counter: u64,
    next_toast_id: u64,
}

/// Fixed DTOs available only to the test harness.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub struct Preview {
    pub title: String,
    pub projects: Vec<Project>,
    pub chats: Vec<Chat>,
    pub nodes: Vec<ChatNode>,
    pub outline: Vec<ChatOutlineItem>,
    pub live: Option<LiveTurn>,
    pub works: Vec<WorkRecord>,
    pub approvals: Vec<PendingApprovalView>,
}

impl AppState {
    /// Retire live data together at either identity boundary (discovery or
    /// stream epoch). Drafts and uncertain submissions have separate owners.
    pub(crate) fn clear_daemon_transients(&mut self) {
        // A previous broker's cards and retry deadline cannot cross epochs.
        // Keep POST ownership until the physical callback releases its lock.
        self.retire_approval_requests();
        self.approvals.clear();
        self.chat.clear_transient_turns();
        self.works.transcript = Default::default();
        self.works.pending_start = None;
        self.works.injections.forget_sent();
        self.works.tool_receipts.clear();
        self.works.plan.clear();
        self.works.plan_explanation = None;
        self.displays = Default::default();
        self.openui.clear();
        self.works.command_events.clear();
        self.works.progress.clear();
        self.works.live_usage = None;
        self.library.items.clear();
        self.library.entries.clear();
        self.library.usage = None;
        self.library.loading = false;
        self.library.loading_more = false;
        self.library.gc_running = false;
        self.library.error = None;
        self.library.next_before_ts_ms = None;
        self.library.next_before_id = None;
        self.library.updating.clear();
        self.library.action = None;
        self.library.usage_open = false;
        self.library.generation = self.library.generation.wrapping_add(1);
    }

    pub fn new() -> Self {
        Self {
            nav: Nav { unassigned_only: true, ..Nav::default() },
            prefs: Prefs { right_collapsed: true, ..Prefs::default() },
            ..Self::default()
        }
    }

    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    pub fn create_project_busy(&self) -> bool {
        self.create_project_pending
            .as_ref()
            .is_some_and(|write| write.daemon.same_daemon(self))
    }

    pub fn chat_write_busy(&self, chat_id: &str, kind: ChatWrite) -> bool {
        self.chat_writes
            .get(&(chat_id.to_owned(), kind))
            .is_some_and(|write| write.daemon.same_daemon(self))
    }

    pub fn tree_write_pending(&self, chat_id: &str) -> bool {
        if self.chat_writes.is_empty() { return false; }
        self.chat_write_busy(chat_id, ChatWrite::Tree)
    }

    pub(crate) fn begin_chat_write(&mut self, key: &(String, ChatWrite)) -> Option<PendingWrite> {
        if self.chat_writes.get(key).is_some_and(|write| write.daemon.same_daemon(self)) {
            return None;
        }
        let pending = PendingWrite {
            operation: self.next_operation(),
            stream: self.conn.stream_generation,
            resync: self.conn.resync_generation,
        };
        let daemon = DaemonIdentity::capture(self);
        self.chat_writes.insert(key.clone(), ChatRequest { pending, daemon });
        Some(pending)
    }

    /// A replaced worker may release its own slot only. Its receipt cannot
    /// authorize a change to data owned by another daemon or operation.
    pub(crate) fn finish_chat_write(&mut self, key: &(String, ChatWrite), operation: u64) -> bool {
        let Some(write) = self.chat_writes.get(key).filter(|w| w.pending.operation == operation) else {
            return false;
        };
        let same = write.daemon.same_daemon(self);
        self.chat_writes.remove(key);
        same
    }

    pub(crate) fn refresh_after_chat_write(&mut self, chat_id: &str) {
        if self.chat.chat_id.as_deref() != Some(chat_id) { return; }
        // The HTTP acknowledgement can arrive before the tree's SSE update.
        self.chat.inbox = ReportInbox::default();
        if self.conn.resync_in_flight {
            // Retire the earlier recovery snapshot without clearing the jump
            // target needed by the replacement group's refresh_request().
            self.chat.window_generation = self.chat.window_generation.wrapping_add(1);
        }
        self.chat.stale = true;
    }

    pub fn forget_chat_writes(&mut self, chat_id: &str) {
        self.displays.chats.remove(chat_id);
        self.works.forget_chat_transcript(chat_id);
        self.works.injections.forget_chat(chat_id);
        self.chat_writes.retain(|(chat, _), _| chat != chat_id);
        self.revert_groups.remove(chat_id);
        self.edit_retries.retain(|(chat, _, _), _| chat != chat_id);
    }

    /// One idempotency key per user operation; reuse it for any safe retry.
    pub fn next_idempotency_key(&self) -> String {
        crate::api::client::idempotency_key()
    }

    pub fn next_operation(&mut self) -> u64 {
        self.idem_counter = self.idem_counter.wrapping_add(1);
        self.idem_counter
    }

    pub fn pending_attachment(&mut self, id: u64) -> Option<&mut AttachmentDraft> {
        self.attachment_mut(id).filter(|file| file.uploading)
    }

    pub(crate) fn attachments(&self) -> impl Iterator<Item = &AttachmentDraft> {
        std::iter::once(&self.composer)
            .chain(self.saved_drafts.values().map(|d| &d.composer))
            .flat_map(|composer| composer.attachments.iter())
            .chain(self.work_attachments.values().flatten())
            .chain(self.works.injections.uploads())
    }

    pub fn attachment_mut(&mut self, id: u64) -> Option<&mut AttachmentDraft> {
        std::iter::once(&mut self.composer)
            .chain(self.saved_drafts.values_mut().map(|d| &mut d.composer))
            .flat_map(|composer| composer.attachments.iter_mut())
            .chain(self.work_attachments.values_mut().flatten())
            .chain(self.works.injections.uploads_mut())
            .find(|a| a.draft_id == id)
    }

    pub fn toast(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.next_toast_id = self.next_toast_id.wrapping_add(1);
        let at_ms = now_ms();
        let ttl_ms = match kind {
            ToastKind::Info | ToastKind::Success => 4_000,
            ToastKind::Warning => 6_000,
            ToastKind::Error => 8_000,
        };
        self.toasts.push(Toast {
            id: self.next_toast_id,
            kind,
            message: message.into(),
            at_ms,
            expires_at_ms: at_ms.saturating_add(ttl_ms),
        });
        if self.toasts.len() > 8 {
            let overflow = self.toasts.len() - 8;
            self.toasts.drain(..overflow);
        }
    }

    /// Removes expired toasts and returns the earliest remaining expiry (if any).
    pub fn prune_toasts(&mut self, now: u64) -> Option<u64> {
        self.toasts.retain(|t| t.expires_at_ms > now);
        self.toasts.iter().map(|t| t.expires_at_ms).min()
    }

    pub fn dream_running(&self) -> bool {
        self.memory
            .dream_runs
            .iter()
            .any(|r| r.status == DreamRunStatus::Running)
            || self.health.as_ref().is_some_and(|h| h.dream_running)
    }

    pub(crate) fn begin_project_write(&mut self, project_id: &str) -> Option<PendingWrite> {
        if self
            .project_writes
            .get(project_id)
            .is_some_and(|w| w.daemon.same_daemon(self))
        {
            return None;
        }
        let pending = PendingWrite {
            operation: self.next_operation(),
            stream: self.conn.stream_generation,
            resync: self.conn.resync_generation,
        };
        let daemon = DaemonIdentity::capture(self);
        self.project_writes
            .insert(project_id.to_owned(), ChatRequest { pending, daemon });
        Some(pending)
    }

    pub(crate) fn finish_project_write(&mut self, project_id: &str, operation: u64) -> bool {
        let Some(write) = self
            .project_writes
            .get(project_id)
            .filter(|w| w.pending.operation == operation)
        else {
            return false;
        };
        let same = write.daemon.same_daemon(self);
        self.project_writes.remove(project_id);
        same
    }

    pub fn active_chat(&self) -> Option<&Chat> {
        let id = self.chat.chat_id.as_deref()?;
        self.chats.iter().find(|c| c.id == id)
    }

    pub fn chat_title(&self) -> String {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return preview.title.clone();
        }
        if self.nav.temporary {
            return "临时聊天".into();
        }
        self.active_chat()
            .map(|c| c.display_title().to_owned())
            .unwrap_or_else(|| "新对话".to_string())
    }

    pub fn selected_work(&self) -> Option<&WorkRecord> {
        // An oversized detail may omit review state. A list row alone must
        // never restore write access before a new detail has been validated.
        if self.works.detail_too_large.is_some() {
            return None;
        }
        let id = self.works.selected.as_deref()?;
        self.works
            .detail
            .as_ref()
            .filter(|w| w.id == id)
            .or_else(|| self.works.list.iter().find(|w| w.id == id))
            .filter(|w| !w.compact && self.work_in_scope(w))
    }

    /// Replace one work record in place (list and detail).
    pub fn upsert_work(&mut self, work: WorkRecord) {
        if self.work_in_scope(&work) {
            self.works.upsert(work);
        }
    }

    pub fn approval_changed(&mut self) {
        self.approvals_generation = self.approvals_generation.wrapping_add(1);
        // An event may account for only one approval. A superseded initial
        // GET must be retried to recover the rest of the pending queue.
        self.approvals_stale |= self.approval_list_in_flight;
    }

    pub fn set_lease(&mut self, lease: DesktopLeaseState) {
        self.lease_generation = self.lease_generation.wrapping_add(1);
        self.lease = lease;
    }

    pub fn dismiss_toast(&mut self, id: u64) {
        self.toasts.retain(|t| t.id != id);
    }

    // Only layout tests can substitute the isolated fixture data below.

    pub fn visible_projects(&self) -> &[Project] {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return &preview.projects;
        }
        &self.projects
    }

    pub fn visible_chats(&self) -> &[Chat] {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return &preview.chats;
        }
        &self.chats
    }

    pub fn visible_nodes(&self) -> &[ChatNode] {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return &preview.nodes;
        }
        &self.chat.nodes
    }

    pub fn visible_outline(&self) -> &[ChatOutlineItem] {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return &preview.outline;
        }
        &self.chat.outline
    }

    pub fn chat_model_key(&self) -> Option<String> {
        self.models
            .chat_choice()
            .map(|c| format!("{}::{}", c.provider.id, c.id))
    }

    pub fn remembered_chat_effort(&self) -> Option<crate::api::dto::ReasoningEffort> {
        if let Some(key) = self.chat_model_key()
            && let Some(&effort) = self.prefs.chat_reasoning_effort_by_model.get(&key)
        {
            return Some(effort);
        }
        self.prefs.display.chat_reasoning_effort
    }

    pub fn remember_chat_effort(&mut self, effort: Option<crate::api::dto::ReasoningEffort>) {
        if let Some(key) = self.chat_model_key() {
            match effort {
                Some(v) => {
                    self.prefs.chat_reasoning_effort_by_model.insert(key, v);
                }
                None => {
                    self.prefs.chat_reasoning_effort_by_model.remove(&key);
                }
            }
        }
        self.prefs.display.chat_reasoning_effort = effort;
    }

    /// Strict precedence: request/composer > active chat > remembered (per-model > global) > binding default.
    pub fn effective_chat_effort(&self) -> Option<crate::api::dto::ReasoningEffort> {
        self.composer
            .effort
            .or_else(|| self.active_chat().and_then(|c| c.reasoning_effort))
            .or_else(|| self.remembered_chat_effort())
            .or_else(|| {
                self.models
                    .chat_choice()
                    .and_then(|c| c.binding.and_then(|b| b.reasoning_effort))
            })
    }

    pub fn visible_live(&self) -> Option<&LiveTurn> {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return preview.live.as_ref();
        }
        self.chat.live.as_ref()
    }

    pub fn visible_works(&self) -> &[WorkRecord] {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return &preview.works;
        }
        &self.works.list
    }

    pub fn visible_approvals(&self) -> &[PendingApprovalView] {
        #[cfg(test)]
        if let Some(preview) = &self.preview {
            return &preview.approvals;
        }
        &self.approvals
    }

    pub fn has_chat_surface(&self) -> bool {
        #[cfg(test)]
        if self.preview.is_some() {
            return true;
        }
        self.chat.chat_id.is_some()
    }

    pub fn is_preview(&self) -> bool {
        #[cfg(test)]
        {
            self.preview.is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
