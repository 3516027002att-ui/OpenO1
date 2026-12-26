//! Only accepted, ordered SSE frames reach this inbox. Never retain display
//! data in preferences, chat drafts, attachment queues or model history.
use super::{AppState, Screen};
use crate::api::dto::EventScope;
use openo1_protocol::PanelContent;
use std::collections::{HashMap, VecDeque};

#[derive(Debug)]
pub(crate) struct Request {
    pub key: u64,
    pub title: String,
    pub content: PanelContent,
    pub automatic: bool,
}

type ByOwner = HashMap<String, VecDeque<Request>>;

#[derive(Debug, Default)]
pub(crate) struct Inbox {
    pub chats: ByOwner,
    pub works: ByOwner,
}

impl AppState {
    pub(super) fn queue_panel(&mut self, scope: EventScope, title: String, content: PanelContent) {
        if matches!(content, PanelContent::File { .. }) && scope.work_id.is_none() {
            return;
        }
        let key = self.next_operation();
        // A child Work can also carry its parent Chat ID. Do not let that
        // turn a background result into a navigation of the current Chat.
        let (map, owner, active) = if let Some(id) = scope.work_id {
            let active =
                self.nav.screen == Screen::Work && self.works.selected.as_ref() == Some(&id);
            (&mut self.displays.works, id, active)
        } else if let Some(id) = scope.chat_id {
            let active = self.nav.screen == Screen::Chat && self.chat.chat_id.as_ref() == Some(&id);
            (&mut self.displays.chats, id, active)
        } else {
            return;
        };
        if owner.is_empty() {
            return;
        }
        let queue = map.entry(owner).or_default();
        queue.push_back(Request {
            key,
            title,
            content,
            automatic: active && queue.is_empty(),
        });
    }

    pub(crate) fn next_panel(&self) -> Option<(&Request, usize)> {
        let queue = match self.nav.screen {
            Screen::Chat => self.displays.chats.get(self.chat.chat_id.as_deref()?)?,
            Screen::Work => self.displays.works.get(self.works.selected.as_deref()?)?,
            _ => return None,
        };
        Some((queue.front()?, queue.len()))
    }

    pub(crate) fn take_panel(&mut self, key: u64, defer: bool) -> Option<Request> {
        let (map, owner) = match self.nav.screen {
            Screen::Chat => (&mut self.displays.chats, self.chat.chat_id.as_deref()?),
            Screen::Work => (&mut self.displays.works, self.works.selected.as_deref()?),
            _ => return None,
        };
        let queue = map.get_mut(owner)?;
        let front = queue.front_mut()?;
        if front.key != key {
            return None;
        }
        if defer {
            front.automatic = false;
            return None;
        }
        let item = queue.pop_front();
        if queue.is_empty() {
            map.remove(owner);
        }
        item
    }
}
