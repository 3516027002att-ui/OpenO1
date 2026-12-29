//! Chat reasoning belongs to a single visible branch. Never serialize it,
//! include it in diagnostics, or rebuild it from historical REST responses.
use std::collections::{HashMap, VecDeque};

const TURN_BYTES: usize = openo1_protocol::event::REASONING_DISPLAY_BYTES;
const RECENT_BYTES: usize = 1024 * 1024;
const RECENT_TURNS: usize = 32;

#[derive(Clone, Default)]
pub struct Reasoning {
    text: String,
    chars: usize,
    visible: bool,
    separate: bool,
    pub incomplete: bool,
    truncated: bool,
    pub expanded: bool,
}

impl std::fmt::Debug for Reasoning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reasoning")
            .field("chars", &self.chars)
            .field("incomplete", &self.incomplete)
            .finish_non_exhaustive()
    }
}

impl Reasoning {
    pub fn byte_capacity(&self) -> usize {
        self.text.capacity()
    }

    pub fn interrupted() -> Self {
        Self {
            incomplete: true,
            ..Default::default()
        }
    }

    pub fn end_step(&mut self) {
        self.separate = self.visible;
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn append(&mut self, delta: &str) {
        if self.truncated || delta.is_empty() {
            return;
        }
        if std::mem::take(&mut self.separate) {
            self.push("\n\n");
        }
        self.push(delta);
    }

    fn push(&mut self, delta: &str) {
        if self.truncated {
            return;
        }
        let take = delta.floor_char_boundary((TURN_BYTES - self.text.len()).min(delta.len()));
        if take < delta.len() {
            self.truncated = true;
            self.incomplete = true;
        }
        let part = &delta[..take];
        let needed = self.text.len() + part.len();
        if needed > self.text.capacity() {
            // Bound the allocated capacity even when a large first delta
            // would make String's next geometric growth overshoot the cap.
            let target = needed
                .max(self.text.capacity().saturating_mul(2))
                .clamp(64, TURN_BYTES);
            self.text.reserve_exact(target - self.text.len());
        }
        self.visible |= !part.trim().is_empty();
        self.chars += part.chars().count();
        self.text.push_str(part);
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn chars(&self) -> usize {
        self.chars
    }

    pub fn warning(&self) -> Option<&'static str> {
        if self.truncated {
            Some("思考过程不完整（已达到显示上限）")
        } else if self.incomplete {
            if self.visible {
                Some("连接中断，仅收到部分思考内容")
            } else {
                Some("从当前步骤开始接收")
            }
        } else {
            None
        }
    }
}

#[cfg(debug_assertions)]
impl From<&str> for Reasoning {
    fn from(text: &str) -> Self {
        let mut reasoning = Self::default();
        reasoning.append(text);
        reasoning
    }
}

#[derive(Debug, Clone, Default)]
pub struct RecentReasoning {
    values: HashMap<String, Reasoning>,
    order: VecDeque<String>,
    bytes: usize,
    // Only the newest entry can have been parked by a snapshot ahead of
    // its terminal event. A new start or terminal consumes this permission.
    awaiting_terminal: bool,
}

impl RecentReasoning {
    pub fn remember(&mut self, turn: String, reasoning: Reasoning, awaiting_terminal: bool) {
        self.awaiting_terminal = false;
        if turn.is_empty() || (!reasoning.incomplete && !reasoning.visible()) {
            return;
        }
        // A late duplicate lifecycle event cannot replace a known disclosure.
        if self.values.contains_key(&turn) {
            return;
        }
        let bytes = reasoning.text.capacity();
        while self.values.len() >= RECENT_TURNS || self.bytes + bytes > RECENT_BYTES {
            let Some(old) = self.order.pop_front() else {
                return;
            };
            if let Some(removed) = self.values.remove(&old) {
                self.bytes -= removed.text.capacity();
            }
        }
        self.bytes += bytes;
        self.order.push_back(turn.clone());
        self.values.insert(turn, reasoning);
        self.awaiting_terminal = awaiting_terminal;
    }

    pub fn seal(&mut self) {
        self.awaiting_terminal = false;
    }

    pub fn mark_interrupted(&mut self) {
        if self.awaiting_terminal
            && let Some(turn) = self.order.back()
            && let Some(prefix) = self.values.get_mut(turn)
        {
            prefix.incomplete = true;
        }
    }

    pub fn is_final(&self, turn: &str) -> bool {
        self.values.contains_key(turn)
            && !(self.awaiting_terminal && self.order.back().is_some_and(|id| id == turn))
    }

    pub fn take_prefix(&mut self, turn: &str) -> Option<Reasoning> {
        if !std::mem::take(&mut self.awaiting_terminal)
            || self.order.back().is_none_or(|id| id != turn)
        {
            return None;
        }
        let prefix = self.values.remove(turn)?;
        self.order.pop_back();
        self.bytes -= prefix.text.capacity();
        Some(prefix)
    }

    /// Move the prefix out before growing it. Returning it to the cache
    /// through remember() will charge its new capacity and evict as needed.
    pub fn join_tail(&mut self, turn: &str, tail: &mut Reasoning) {
        if let Some(mut prefix) = self.take_prefix(turn) {
            prefix.append(tail.text());
            prefix.incomplete = true;
            prefix.truncated |= tail.truncated;
            *tail = prefix;
        }
    }

    pub fn get(&self, turn: &str) -> Option<&Reasoning> {
        self.values.get(turn)
    }

    pub fn get_mut(&mut self, turn: &str) -> Option<&mut Reasoning> {
        self.values.get_mut(turn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_a_valid_utf8_prefix_and_never_logs_text() {
        let mut reasoning = Reasoning::default();
        reasoning.append(&"a".repeat(TURN_BYTES - 4));
        reasoning.append("界🌍");
        reasoning.append("z");
        assert_eq!(reasoning.text().len(), TURN_BYTES - 1);
        assert!(reasoning.text().ends_with('界'));
        assert_eq!(reasoning.chars(), TURN_BYTES - 3);
        assert!(reasoning.incomplete && reasoning.warning().unwrap().contains("上限"));
        assert!(!format!("{reasoning:?}").contains('界'));
    }

    #[test]
    fn joined_tail_is_recharged_once_and_evicts_in_fifo_order() {
        let mut recent = RecentReasoning::default();
        for i in 0..4 {
            let mut value = Reasoning::default();
            value.append(&"a".repeat(if i == 3 { TURN_BYTES / 2 } else { TURN_BYTES }));
            recent.remember(i.to_string(), value, false);
        }
        let mut prefix = Reasoning::interrupted();
        prefix.append("界");
        prefix.expanded = true;
        recent.remember("t".into(), prefix, true);
        let mut tail = Reasoning::interrupted();
        tail.append(&"b".repeat(TURN_BYTES - 5));
        tail.append("🌍");
        recent.join_tail("t", &mut tail);
        assert!(tail.expanded && tail.incomplete && tail.truncated);
        assert_eq!(tail.text().len(), TURN_BYTES - 2);
        assert_eq!(tail.chars(), TURN_BYTES - 4);
        assert_eq!(recent.order.len(), 4);
        assert_eq!(recent.bytes, 3 * TURN_BYTES + TURN_BYTES / 2);
        let charged = tail.text.capacity();
        recent.remember("t".into(), tail, false);
        assert!(recent.get("0").is_none() && recent.get("1").is_some());
        assert!(recent.is_final("t") && recent.take_prefix("t").is_none());
        assert_eq!(recent.order.len(), recent.values.len());
        assert_eq!(recent.bytes, 2 * TURN_BYTES + TURN_BYTES / 2 + charged);
        assert!(recent.bytes <= RECENT_BYTES);
    }

    #[test]
    fn join_preserves_truncation_even_when_the_tail_already_hit_its_limit() {
        let mut recent = RecentReasoning::default();
        recent.remember("t".into(), Reasoning::interrupted(), true);
        let mut tail = Reasoning::interrupted();
        tail.append(&"b".repeat(TURN_BYTES - 1));
        tail.append("界");
        recent.join_tail("t", &mut tail);
        tail.append("x");
        assert_eq!(tail.text().len(), TURN_BYTES - 1);
        assert!(tail.warning().unwrap().contains("上限"));
    }

    #[test]
    fn fifo_bounds_allocated_bytes_and_empty_interrupted_turns() {
        let mut recent = RecentReasoning::default();
        for i in 0..5 {
            let mut reasoning = Reasoning::default();
            reasoning.append(&"x".repeat(TURN_BYTES));
            recent.remember(i.to_string(), reasoning, false);
        }
        assert!(recent.get("0").is_none());
        assert!(recent.get("4").is_some());
        assert!(recent.bytes <= RECENT_BYTES);
        for i in 0..RECENT_TURNS + 1 {
            recent.remember(
                format!("gap-{i}"),
                Reasoning {
                    incomplete: true,
                    ..Default::default()
                },
                false,
            );
        }
        assert!(recent.get("gap-0").is_none());
        assert_eq!(recent.values.len(), RECENT_TURNS);
        assert_eq!(recent.order.len(), RECENT_TURNS);
        assert_eq!(recent.bytes, 0);
    }
}
