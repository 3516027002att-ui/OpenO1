//! Requests whose results share one on-screen list must also share a read
//! generation. Writing one item invalidates the list, not unrelated views.
use std::collections::BTreeMap;

use super::state::{AppState, ConnPhase, MemoryView, PendingWrite, ToastKind};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PanelRead {
    Providers,
    ProviderTest(String),
    Bindings,
    Settings,
    Memories,
    Recall,
    Mesh,
    Threads,
    Entries,
    ProjectMemories,
    DreamConfig,
    DreamRuns,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PanelWrite {
    Provider,
    ModelProfile,
    Binding,
    SearchFallback,
    Memory(Option<String>),
    ProjectMemory(Option<String>),
    Thread(String),
    DreamConfig,
    DreamRun,
    DreamCancel,
}

#[derive(Debug, Default)]
pub struct PanelRequests {
    reads: BTreeMap<PanelRead, PendingWrite>,
    writes: BTreeMap<PanelWrite, PendingWrite>,
}

impl AppState {
    pub fn panel_write_pending(&self, key: &PanelWrite) -> bool {
        self.panel_requests.writes.get(key).is_some_and(|stamp| stamp.current(&self.conn))
    }

    fn panel_request(&mut self) -> PendingWrite {
        PendingWrite {
            operation: self.next_operation(),
            stream: self.conn.stream_generation,
            resync: self.conn.resync_generation,
        }
    }

    pub fn retire_panel_requests(&mut self) {
        self.panel_requests = PanelRequests::default();
        self.models = Default::default();
        // Keep only the user's filters across daemon changes.
        self.memory = MemoryView {
            layer: self.memory.layer,
            status: self.memory.status,
            ..Default::default()
        };
    }

    pub fn invalidate_dream_runs(&mut self) {
        self.invalidate_panel_read(&PanelRead::DreamRuns);
        self.memory.dream_runs_stale = true;
    }

    /// Retire reads immediately, even when the memory page is hidden. The adapter
    /// coalesces new reads when the page is visible again.
    pub fn invalidate_dream_data(&mut self) {
        self.memory.dream_data_stale = true;
        for key in [
            PanelRead::Memories,
            PanelRead::Recall,
            PanelRead::Mesh,
            PanelRead::Threads,
            PanelRead::Entries,
            PanelRead::DreamConfig,
        ] {
            self.invalidate_panel_read(&key);
        }
        self.memory.recall_hits.clear();
    }

    pub fn begin_panel_read(&mut self, key: PanelRead) -> PendingWrite {
        let stamp = self.panel_request();
        match &key {
            PanelRead::Providers => self.models.loading = true,
            PanelRead::Bindings => self.models.bindings_ready = false,
            PanelRead::Memories => self.memory.loading = true,
            PanelRead::Recall => {
                self.memory.recall_loading = true;
                self.memory.recall_error = None;
            }
            PanelRead::ProjectMemories => {
                self.memory.project_memories_loading = true;
                self.memory.project_memories_error = None;
            }
            _ => {}
        }
        self.panel_requests.reads.insert(key, stamp);
        stamp
    }

    pub fn panel_read_pending(&self, key: &PanelRead) -> bool {
        self.panel_requests.reads.contains_key(key)
    }

    pub fn invalidate_panel_read(&mut self, key: &PanelRead) {
        self.panel_requests.reads.remove(key);
        match key {
            PanelRead::Providers => self.models.loading = false,
            PanelRead::Memories => self.memory.loading = false,
            PanelRead::Recall => self.memory.recall_loading = false,
            PanelRead::ProjectMemories => self.memory.project_memories_loading = false,
            _ => {}
        }
    }

    pub fn finish_panel_read(&mut self, key: &PanelRead, stamp: PendingWrite) -> bool {
        if self.panel_requests.reads.get(key) != Some(&stamp) {
            return false;
        }
        self.invalidate_panel_read(key);
        self.conn.phase == ConnPhase::Ready
            && self.conn.resync_pending.is_none()
            && stamp.current(&self.conn)
    }

    pub fn begin_panel_write(&mut self, key: PanelWrite) -> Option<PendingWrite> {
        if self
            .panel_requests
            .writes
            .get(&key)
            .is_some_and(|s| s.current(&self.conn))
        {
            self.toast(ToastKind::Info, "上次操作仍在处理中");
            return None;
        }
        if key == PanelWrite::Provider {
            self.models.provider_write_pending = true;
        }
        let stamp = self.panel_request();
        self.panel_requests.writes.insert(key, stamp);
        Some(stamp)
    }

    pub fn finish_panel_write(&mut self, key: &PanelWrite, stamp: PendingWrite) -> bool {
        if self.panel_requests.writes.get(key) != Some(&stamp) {
            return false;
        }
        self.panel_requests.writes.remove(key);
        if *key == PanelWrite::Provider {
            self.models.provider_write_pending = false;
        }
        self.conn.phase == ConnPhase::Ready
            && self.conn.resync_pending.is_none()
            && stamp.current(&self.conn)
    }
}
