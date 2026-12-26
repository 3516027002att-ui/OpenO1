//! Keep a paged sidebar in the same order as the daemon without reloading
//! an arbitrary number of pages after a single metadata change.

use std::cmp::Reverse;

use crate::api::dto::{Chat, WorkRecord};

pub(crate) trait Row {
    fn id(&self) -> &str;
    fn set_pin(&mut self, pinned: bool);
    fn key(&self) -> (bool, Reverse<(bool, u64, &str)>);
}

impl Row for Chat {
    fn id(&self) -> &str { &self.id }
    fn set_pin(&mut self, pinned: bool) { self.pinned = pinned; }
    fn key(&self) -> (bool, Reverse<(bool, u64, &str)>) {
        (self.archived, Reverse((self.pinned, self.last_message_at_ms, &self.id)))
    }
}

impl Row for WorkRecord {
    fn id(&self) -> &str { &self.id }
    fn set_pin(&mut self, pinned: bool) { self.pinned = pinned; }
    fn key(&self) -> (bool, Reverse<(bool, u64, &str)>) {
        (self.archived, Reverse((self.pinned, self.updated_at_ms, &self.id)))
    }
}

/// An unpinned row or retained selection can sit beyond the server cursor.
/// Merge it back into the right position after deduplicating a continuation.
pub(crate) fn order<T: Row>(rows: &mut [T]) {
    if !rows.is_sorted_by(|a, b| a.key() <= b.key()) {
        rows.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    }
}

/// Returns false when a new first page is required. The server resolves
/// after_id using the row's *current* keys. A pin on the cursor itself must
/// therefore continue from its previous neighbour, never its new position.
pub(crate) fn repin<T: Row>(
    rows: &mut [T],
    cursor: &mut Option<String>,
    id: &str,
    pinned: bool,
) -> bool {
    reposition(rows, cursor, id, |row| row.set_pin(pinned))
}

/// Reuse the same cursor repair for a chat moving up after its first message.
pub(crate) fn reposition<T: Row>(
    rows: &mut [T],
    cursor: &mut Option<String>,
    id: &str,
    update: impl FnOnce(&mut T),
) -> bool {
    // A detail response may have changed a timestamp since the last page.
    order(rows);
    let Some(index) = rows.iter().position(|row| row.id() == id) else {
        return false;
    };
    let moved_cursor = cursor.as_deref() == Some(id);
    if moved_cursor {
        *cursor = index.checked_sub(1).map(|i| rows[i].id().to_owned());
    }
    update(&mut rows[index]);
    // Already loaded pages are sorted. Move just one row in-place, with
    // no clones of the payload and no second copy of the list.
    let key = rows[index].key();
    let left = rows[..index].partition_point(|row| row.key() < key);
    if left < index {
        rows[left..=index].rotate_right(1);
    } else {
        let right = rows[index + 1..].partition_point(|row| row.key() < key);
        rows[index..=index + right].rotate_left(1);
    }
    !moved_cursor || cursor.is_some()
}
