//! Bounded, viewport-driven thumbnail work. A slot covers both the HTTP
//! transfer and Rune's asynchronous decode, including images no longer visible.
use std::time::Duration;
use rune::Tx;
use crate::api::dto::ContentItem;
use crate::app::{AppState, ConnPhase, Screen};
use crate::app::state::now_ms;
use crate::features::artifacts;
use crate::ui::Root;
use crate::ui::state::{PreviewFailure, UiState};

const CAPACITY: usize = 16;
const MAX_IN_FLIGHT: usize = 2;
const MAX_FAILURES: usize = 64;
const SIDE: u32 = 384;
const PIXELS: u64 = SIDE as u64 * SIDE as u64;
const ADJACENT: usize = 2;

fn limits() -> rune::ImageLimits {
    rune::ImageLimits::new()
        .with_max_side(SIDE)
        .with_max_pixels(PIXELS)
        .with_max_alloc(PIXELS * 4)
        .with_max_source_side(10_000)
        .with_max_source_pixels(48_000_000)
        .with_max_source_alloc(128 * 1024 * 1024)
        .with_first_frame_only(true)
}

// Hashing the encoded bytes can be expensive. Call this on the file worker.
pub(crate) fn local_image(cache: &rune::ImageCache, bytes: std::sync::Arc<[u8]>) -> rune::Image {
    cache.load_scaled_with_limits(bytes, SIDE as f32 / 2.0, 2.0, limits())
}

/// No allocation on the steady-state path. Reserve slots for the composer
/// and actual viewport first. The remainder may be used by nearby rows.
fn update_wanted<'a>(app: &'a AppState, ui: &mut UiState) {
    let mut ids = [""; CAPACITY];
    let mut len = 0;
    let mut push = |id: &'a str| {
        if !ids[..len].contains(&id) {
            ids[len] = id;
            len += 1;
        }
        len == CAPACITY
    };
    'collect: {
        if app.nav.screen == Screen::Library {
            for entry in &app.library.entries {
                if entry.mime_type.starts_with("image/")
                    && !entry.mime_type.eq_ignore_ascii_case("image/svg+xml")
                    && entry.byte_len <= artifacts::MAX_PREVIEW_DOWNLOAD_BYTES
                    && let Some(aid) = entry
                        .artifact_id
                        .as_deref()
                        .or(entry.fallback_artifact_id.as_deref())
                    && aid.starts_with("art_")
                    && push(aid)
                {
                    break 'collect;
                }
            }
            for item in &app.library.items {
                if item.mime_type.starts_with("image/")
                    && !item.mime_type.eq_ignore_ascii_case("image/svg+xml")
                    && item.byte_len <= artifacts::MAX_PREVIEW_DOWNLOAD_BYTES
                    && item.artifact_id.starts_with("art_")
                    && push(&item.artifact_id)
                {
                    break 'collect;
                }
            }
            break 'collect;
        }
        for attachment in &app.composer.attachments {
            if attachment.mime.starts_with("image/")
                && !attachment.mime.eq_ignore_ascii_case("image/svg+xml")
                && let Some(id) = &attachment.artifact_id
                && id.starts_with("art_")
                && push(id)
            {
                break 'collect;
            }
        }
        let nodes = app.visible_nodes();
        let offset = usize::from(app.chat.has_more_before);
        let start = ui.visible_message_rows.start.saturating_sub(offset).min(nodes.len());
        let end = ui.visible_message_rows.end.saturating_sub(offset).min(nodes.len());
        if start >= end { break 'collect; }
        let indices = (start..end)
            .chain((start.saturating_sub(ADJACENT)..start).rev())
            .chain(end..end.saturating_add(ADJACENT).min(nodes.len()));
        for index in indices {
            for item in &nodes[index].attachments {
                if let ContentItem::ImageArtifact { artifact_id, .. } = item
                    && push(artifact_id) {
                    break 'collect;
                }
            }
        }
    }
    if ui.preview_wanted.iter().map(String::as_str).eq(ids[..len].iter().copied()) {
        return;
    }
    ui.preview_wanted.truncate(len);
    for (index, id) in ids[..len].iter().enumerate() {
        if let Some(slot) = ui.preview_wanted.get_mut(index) {
            if slot != id {
                slot.clear();
                slot.push_str(id);
            }
        } else {
            ui.preview_wanted.push((*id).to_owned());
        }
        if let Some(i) = ui.preview_order.iter().position(|s| s == id)
            && let Some(hit) = ui.preview_order.remove(i) {
            ui.preview_order.push_back(hit);
        }
    }
}

fn finish_decodes(ui: &mut UiState) -> bool {
    let mut changed = false;
    while let Some(id) = ui.preview_loading.iter()
        .find(|id| ui.previews.get(*id).is_some_and(|image| image.is_ready() || image.error().is_some()))
        .cloned() {
        changed = true;
        ui.preview_loading.remove(&id);
        if ui.previews[&id].error().is_some() {
            ui.previews.remove(&id);
            ui.preview_order.retain(|s| s != &id);
            failed(ui, id, false);
        } else {
            ui.preview_failures.remove(&id);
        }
    }
    changed
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    if root.app.is_preview() { return false; }
    let ui = &mut root.ui;
    let mut changed = finish_decodes(ui);
    if !matches!(root.app.nav.screen, Screen::Chat | Screen::Library)
        || root.app.conn.phase != ConnPhase::Ready
        || root.app.client.is_none() || ui.images.is_none() {
        return changed;
    }
    update_wanted(&root.app, ui);
    if ui.preview_wanted.is_empty() { return changed; }
    let now = now_ms();
    let mut retry = None::<u64>;
    for index in 0..root.ui.preview_wanted.len() {
        let ui = &root.ui;
        if ui.preview_loading.len() >= MAX_IN_FLIGHT { break; }
        let id = &ui.preview_wanted[index];
        if ui.previews.contains_key(id) || ui.preview_loading.contains(id) { continue; }
        if let Some(failure) = ui.preview_failures.get(id) {
            let Some(deadline) = failure.retry_at_ms else { continue };
            if deadline > now {
                retry = Some(retry.map_or(deadline, |t| t.min(deadline)));
                continue;
            }
        }
        changed |= start(root, id.clone());
    }
    if let Some(deadline) = retry {
        tx.wake_after(Duration::from_millis(deadline.saturating_sub(now)));
    }
    changed
}

pub(super) fn retry(root: &mut Root, id: String) {
    root.ui.preview_failures.remove(&id);
    if let Some(handle) = &root.ui.handle { handle.wake(); }
}

fn make_room(ui: &mut UiState) -> bool {
    if ui.previews.len() < CAPACITY { return true; }
    let Some(position) = ui.preview_order.iter().position(|id|
        !ui.preview_loading.contains(id) && !ui.preview_wanted.contains(id))
    else { return false };
    if let Some(old) = ui.preview_order.remove(position) {
        ui.previews.remove(&old);
    }
    ui.previews.len() < CAPACITY
}

fn failed(ui: &mut UiState, id: String, retryable: bool) {
    let attempts = ui.preview_failures.get(&id).map_or(0, |f| f.attempts);
    let now = now_ms();
    let delay = (1_000u64 << attempts.min(6)).min(60_000);
    if !ui.preview_failures.contains_key(&id) && ui.preview_failures.len() >= MAX_FAILURES {
        if let Some(old) = ui.preview_failures.iter()
            .filter(|(key, _)| !ui.preview_wanted.contains(key))
            .min_by_key(|(_, f)| f.failed_at_ms)
            .map(|(k, _)| k.clone()) {
            ui.preview_failures.remove(&old);
        }
    }
    ui.preview_failures.insert(id, PreviewFailure {
        attempts: attempts.saturating_add(1),
        retry_at_ms: retryable.then(|| now.saturating_add(delay)),
        failed_at_ms: now,
    });
}

fn start(root: &mut Root, id: String) -> bool {
    let (Some(handle), Some(client), Some(cache)) =
        (root.ui.handle.clone(), root.app.client.clone(), root.ui.images.clone()) else { return false };
    if !root.ui.preview_loading.insert(id.clone()) { return false; }
    let key = id.clone();
    let result = rune::task::spawn("openo1-thumbnail", move || {
        // Conversion to Arc<[u8]> and hashing the encoded source are synchronous
        // in this Rune revision. Do both here, never on the UI thread.
        let image = super::worker_result(|| {
            artifacts::download(&client, &key).map(|bytes|
                cache.load_scaled_with_limits(bytes, SIDE as f32 / 2.0, 2.0, limits()))
        });
        handle.update(move |root, tx| {
            let ui = &mut root.ui;
            match image {
                Ok(image) if make_room(ui) => {
                    ui.preview_order.push_back(key.clone());
                    ui.previews.insert(key, image);
                }
                Ok(_) => { ui.preview_loading.remove(&key); }
                Err(e) => {
                    ui.preview_loading.remove(&key);
                    failed(ui, key, e.is_retryable());
                }
            }
            tx.request_poll();
        });
    });
    if result.is_err() {
        root.ui.preview_loading.remove(&id);
        failed(&mut root.ui, id, false);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::window::fixture_node;
    use std::sync::Arc;

    fn image_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1024, 512);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&vec![127; 1024 * 512 * 4]).unwrap();
        }
        bytes
    }

    #[test]
    fn real_png_is_scaled_and_corrupt_data_releases_its_slot() {
        let mut ui = UiState::new();
        let (wake, ready) = std::sync::mpsc::channel();
        let cache = rune::ImageCache::new(Arc::new(move || { let _ = wake.send(()); }));
        for (key, bytes) in [("ok", image_bytes()), ("bad", vec![1,2,3])] {
            let handle = cache.load_scaled_with_limits(bytes, SIDE as f32 / 2.0, 2.0, limits());
            // Without a GPU uploader wait() can return before Rune publishes is_ready().
            while !handle.is_ready() && handle.error().is_none() {
                ready.recv_timeout(Duration::from_secs(5)).expect("thumbnail decode wake");
            }
            if key == "ok" {
                assert_eq!(handle.wait().unwrap(), [384, 192]);
            } else {
                assert!(handle.wait().is_err());
            }
            ui.preview_order.push_back(key.to_owned());
            ui.preview_loading.insert(key.to_owned());
            ui.previews.insert(key.to_owned(), handle);
        }
        assert!(finish_decodes(&mut ui));
        assert!(!finish_decodes(&mut ui));
        assert!(ui.preview_loading.is_empty());
        assert_eq!(ui.previews.len(), 1);
        assert_eq!(ui.preview_order.front().unwrap(), "ok");
        assert_eq!(ui.preview_order.len(), 1);
        assert_eq!(ui.preview_failures["bad"].retry_at_ms, None);
    }

    #[test]
    fn viewport_excludes_pagination_rows_and_prioritizes_visible_images() {
        let mut root = Root::new();
        root.app.chat.has_more_before = true;
        root.app.chat.nodes = (0..32).map(|depth| {
            let mut node = fixture_node(depth);
            node.attachments.push(ContentItem::ImageArtifact {
                artifact_id: node.id.clone(), mime_type: "image/png".into(),
                width: None, height: None, detail: None,
            });
            node
        }).collect();
        root.ui.visible_message_rows = 0..1;
        update_wanted(&root.app, &mut root.ui);
        assert!(root.ui.preview_wanted.is_empty());
        root.ui.visible_message_rows = 5..7;
        update_wanted(&root.app, &mut root.ui);
        assert_eq!(root.ui.preview_wanted, ["n4", "n5", "n3", "n2", "n6", "n7"]);
        root.ui.visible_message_rows = 2..32;
        update_wanted(&root.app, &mut root.ui);
        assert_eq!(root.ui.preview_wanted.len(), CAPACITY);
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = cache.load(image_bytes());
        image.wait().unwrap();
        for id in root.ui.preview_wanted.clone() {
            root.ui.previews.insert(id.clone(), image.clone());
            root.ui.preview_order.push_back(id);
        }
        for _ in 0..10 {
            update_wanted(&root.app, &mut root.ui);
            assert!(!make_room(&mut root.ui));
            assert_eq!(root.ui.previews.len(), CAPACITY);
        }
        root.ui.visible_message_rows = 3..32;
        update_wanted(&root.app, &mut root.ui);
        assert!(make_room(&mut root.ui));
        assert!(!root.ui.previews.contains_key("n1"));
    }

    #[test]
    fn retry_history_is_bounded_and_visible_failures_are_not_evicted() {
        let mut ui = UiState::new();
        ui.preview_wanted.push("first".to_owned());
        failed(&mut ui, "first".to_owned(), false);
        for index in 0..MAX_FAILURES * 2 {
            failed(&mut ui, index.to_string(), true);
        }
        assert_eq!(ui.preview_failures.len(), MAX_FAILURES);
        assert!(ui.preview_failures["first"].retry_at_ms.is_none());
        failed(&mut ui, "first".to_owned(), true);
        let failure = &ui.preview_failures["first"];
        assert_eq!(failure.retry_at_ms, Some(failure.failed_at_ms + 2_000));
    }
}
