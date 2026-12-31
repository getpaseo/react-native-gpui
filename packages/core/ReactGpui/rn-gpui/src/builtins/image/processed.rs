//! Images drawn through the app's own loader rather than GPUI's: a tint or a
//! blur has to be applied to the pixels, and a repeating image needs them to
//! tile.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{App, ImageCacheError, RenderImage, Window};
use image::{imageops, Frame, RgbaImage};

use super::render_image_bytes;

const MAX_PROCESSED_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROCESSED_IMAGE_ENTRIES: usize = 64;

enum Entry {
    Loading,
    Ready(Arc<RenderImage>),
    Failed(Arc<anyhow::Error>),
}

struct CacheEntry {
    entry: Entry,
    bytes: usize,
    used: u64,
}

struct ProcessedImageCache {
    entries: HashMap<String, CacheEntry>,
    mounted: HashMap<i32, String>,
    dropped: Vec<Arc<RenderImage>>,
    total_bytes: usize,
    failed_count: usize,
    max_bytes: usize,
    max_entries: usize,
    clock: u64,
}

impl Default for ProcessedImageCache {
    fn default() -> Self {
        Self::new(MAX_PROCESSED_IMAGE_BYTES, MAX_PROCESSED_IMAGE_ENTRIES)
    }
}

impl ProcessedImageCache {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            mounted: HashMap::new(),
            dropped: Vec::new(),
            total_bytes: 0,
            failed_count: 0,
            max_bytes,
            max_entries,
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn queue_if_unreferenced(&mut self, entry: Entry, keep_ptr: Option<*const RenderImage>) {
        let Entry::Ready(image) = entry else {
            return;
        };
        if keep_ptr.is_some_and(|ptr| Arc::as_ptr(&image) == ptr) {
            return;
        }
        if Arc::strong_count(&image) == 1 {
            self.dropped.push(image);
        }
    }

    fn get(&mut self, key: &str) -> Option<&Entry> {
        let stamp = self.tick();
        let item = self.entries.get_mut(key)?;
        item.used = stamp;
        Some(&item.entry)
    }

    fn insert(&mut self, key: String, entry: Entry) {
        let bytes = entry_bytes(&entry);
        let is_failed = matches!(entry, Entry::Failed(_));
        let stamp = self.tick();
        let keep_ptr = match &entry {
            Entry::Ready(image) => Some(Arc::as_ptr(image)),
            Entry::Loading | Entry::Failed(_) => None,
        };
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes -= previous.bytes;
            if matches!(previous.entry, Entry::Failed(_)) {
                self.failed_count = self.failed_count.saturating_sub(1);
            }
            self.queue_if_unreferenced(previous.entry, keep_ptr);
        }
        if is_failed {
            self.failed_count += 1;
        }
        self.entries.insert(
            key.clone(),
            CacheEntry {
                entry,
                bytes,
                used: stamp,
            },
        );
        self.total_bytes += bytes;
        self.evict_excess(&key);
    }

    fn prune_unpinned_errors(&mut self) {
        if self.failed_count == 0 {
            return;
        }
        let pinned: HashSet<&str> = self.mounted.values().map(String::as_str).collect();
        let stale: Vec<String> = self
            .entries
            .iter()
            .filter(|(key, item)| {
                matches!(item.entry, Entry::Failed(_)) && !pinned.contains(key.as_str())
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            if let Some(removed) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                if matches!(removed.entry, Entry::Failed(_)) {
                    self.failed_count = self.failed_count.saturating_sub(1);
                }
            }
        }
    }

    fn show(&mut self, tag: i32, key: Option<String>) {
        if self.mounted.get(&tag).map(String::as_str) == key.as_deref() {
            return;
        }
        self.prune_unpinned_errors();
        let previous = match key {
            Some(key) => self.mounted.insert(tag, key),
            None => self.mounted.remove(&tag),
        };
        if previous.is_some() {
            self.prune_unpinned_errors();
        }
    }

    fn evict_excess(&mut self, keep_key: &str) {
        while self.total_bytes > self.max_bytes || self.entries.len() > self.max_entries {
            let victim = self
                .entries
                .iter()
                .filter(|(key, item)| {
                    key.as_str() != keep_key && !matches!(item.entry, Entry::Loading)
                })
                .min_by_key(|(_, item)| item.used)
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes -= removed.bytes;
                if matches!(removed.entry, Entry::Failed(_)) {
                    self.failed_count = self.failed_count.saturating_sub(1);
                }
                self.queue_if_unreferenced(removed.entry, None);
            }
        }
    }

    fn trim_unpinned(&mut self) {
        let pinned: HashSet<&str> = self.mounted.values().map(String::as_str).collect();
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(key, item)| {
                !pinned.contains(key.as_str()) && !matches!(item.entry, Entry::Loading)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(removed) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                if matches!(removed.entry, Entry::Failed(_)) {
                    self.failed_count = self.failed_count.saturating_sub(1);
                }
                self.queue_if_unreferenced(removed.entry, None);
            }
        }
        if self.entries.is_empty() {
            self.entries.shrink_to_fit();
        }
    }

    fn clear_settled(&mut self) {
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, item)| !matches!(item.entry, Entry::Loading))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(removed) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                if matches!(removed.entry, Entry::Failed(_)) {
                    self.failed_count = self.failed_count.saturating_sub(1);
                }
                self.queue_if_unreferenced(removed.entry, None);
            }
        }
        self.mounted.clear();
        self.entries.shrink_to_fit();
    }

    fn take_dropped(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.dropped)
    }

    #[cfg(test)]
    fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

fn entry_bytes(entry: &Entry) -> usize {
    match entry {
        Entry::Ready(image) => render_image_bytes(image),
        Entry::Loading | Entry::Failed(_) => 0,
    }
}

static CACHE: OnceLock<Mutex<ProcessedImageCache>> = OnceLock::new();

fn cache() -> &'static Mutex<ProcessedImageCache> {
    CACHE.get_or_init(|| Mutex::new(ProcessedImageCache::default()))
}

pub(crate) fn clear_cache() {
    if let Some(cache) = CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_settled();
    }
}

pub(crate) fn trim_unpinned() {
    if let Some(cache) = CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .trim_unpinned();
    }
}

pub(crate) fn release_node(tag: i32) {
    if let Some(cache) = CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .show(tag, None);
    }
}

pub(crate) fn take_dropped() -> Vec<Arc<RenderImage>> {
    let Some(cache) = CACHE.get() else {
        return Vec::new();
    };
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take_dropped()
}

/// Replaces the colour of every pixel with `tint`, keeping its alpha.
fn tinted(image: &mut RgbaImage, tint: u32) {
    let [red, green, blue] = [(tint >> 16) as u8, (tint >> 8) as u8, tint as u8];
    let opacity = f32::from((tint >> 24) as u8) / 255.0;
    for pixel in image.pixels_mut() {
        pixel.0 = [
            red,
            green,
            blue,
            (f32::from(pixel.0[3]) * opacity).round() as u8,
        ];
    }
}

fn process(bytes: &[u8], tint: u32, blur: f32) -> anyhow::Result<Arc<RenderImage>> {
    let mut rgba = image::load_from_memory(bytes)?.into_rgba8();
    if blur > 0.0 {
        rgba = imageops::blur(&rgba, blur / 2.0);
    }
    if tint >> 24 != 0 {
        tinted(&mut rgba, tint);
    }
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![Frame::new(rgba)])))
}

/// The decoded image for `uri`, loading it on first ask: `None` while it loads.
pub(crate) fn image(
    uri: &str,
    tint: u32,
    blur: f32,
    tag: Option<i32>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    let key = format!("{uri}|{tint}|{}", blur.to_bits());
    let (result, dropped) = {
        let mut entries = cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tag) = tag {
            entries.show(tag, Some(key.clone()));
        }
        let result = match entries.get(&key) {
            Some(Entry::Ready(image)) => Some(Some(Ok(image.clone()))),
            Some(Entry::Failed(error)) => Some(Some(Err(ImageCacheError::Other(error.clone())))),
            Some(Entry::Loading) => Some(None),
            None => {
                entries.insert(key.clone(), Entry::Loading);
                None
            }
        };
        (result, entries.take_dropped())
    };
    super::drop_images(dropped, Some(window), cx);
    if let Some(result) = result {
        return result;
    }
    let client = cx.http_client();
    let executor = cx.background_executor().clone();
    let uri = uri.to_owned();
    cx.spawn(async move |cx| {
        let loaded = match crate::image_loader::load_bytes(&uri, client).await {
            Ok(bytes) => {
                let decoded = executor
                    .spawn(async move { process(&bytes, tint, blur) })
                    .await;
                if decoded.is_err() {
                    crate::image_loader::remove_cached_bytes(&uri);
                }
                decoded
            }
            Err(error) => Err(anyhow::anyhow!(error)),
        };
        let entry = match loaded {
            Ok(image) => Entry::Ready(image),
            Err(error) => Entry::Failed(Arc::new(error)),
        };
        let dropped = {
            let mut entries = cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.insert(key, entry);
            entries.take_dropped()
        };
        cx.update(|cx| {
            super::drop_images(dropped, None, cx);
            cx.refresh_windows();
        });
    })
    .detach();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_render_image(width: u32, height: u32) -> Arc<RenderImage> {
        let rgba = RgbaImage::new(width, height);
        Arc::new(RenderImage::new(vec![Frame::new(rgba)]))
    }

    #[test]
    fn processed_image_cache_evicts_oldest_entries_past_4mb_limit() {
        let mut local = ProcessedImageCache::default();

        // Six 512x512 RGBA images = 6 MiB total, exceeding the 4 MiB cap.
        for i in 0..6 {
            let key = format!("test-img-{i}");
            local.insert(key, Entry::Ready(synthetic_render_image(512, 512)));
        }

        assert!(
            local.total_bytes() <= MAX_PROCESSED_IMAGE_BYTES,
            "total bytes {} exceeded 4 MiB cap",
            local.total_bytes()
        );
        assert!(
            !local.contains_key("test-img-0"),
            "oldest processed image should have been evicted once cache exceeded 4 MiB"
        );
        assert!(
            !local.contains_key("test-img-1"),
            "second oldest processed image should have been evicted once cache exceeded 4 MiB"
        );
        assert!(
            local.contains_key("test-img-5"),
            "most recent processed image should remain cached"
        );
    }

    #[test]
    fn processed_image_lru_keeps_recently_accessed_entry() {
        let mut local = ProcessedImageCache::default();
        for i in 0..4 {
            local.insert(
                format!("img-{i}"),
                Entry::Ready(synthetic_render_image(512, 512)),
            );
        }
        // Touch img-0 so img-1 becomes the least recently used entry.
        assert!(matches!(local.get("img-0"), Some(Entry::Ready(_))));
        local.insert(
            "img-4".to_owned(),
            Entry::Ready(synthetic_render_image(512, 512)),
        );
        assert!(local.contains_key("img-0"));
        assert!(!local.contains_key("img-1"));
        assert_eq!(local.total_bytes(), MAX_PROCESSED_IMAGE_BYTES);
    }

    #[test]
    fn processed_image_replacement_and_eviction_skip_shared_images() {
        let mut local = ProcessedImageCache::new(8 * 1024 * 1024, 16);
        let shared = synthetic_render_image(1024, 1024);
        local.insert("shared".to_owned(), Entry::Ready(shared.clone()));

        let unshared = synthetic_render_image(1024, 1024);
        let weak_unshared = Arc::downgrade(&unshared);
        local.insert("unshared".to_owned(), Entry::Ready(unshared));

        // Replacing "shared" while external Arc exists must skip atlas drop.
        let replacement = synthetic_render_image(1024, 1024);
        let weak_replacement = Arc::downgrade(&replacement);
        local.insert("shared".to_owned(), Entry::Ready(replacement));
        assert!(local.take_dropped().is_empty());

        // Inserting a third 4 MiB image evicts "unshared" (LRU, unreferenced) -> queued!
        local.insert(
            "third".to_owned(),
            Entry::Ready(synthetic_render_image(1024, 1024)),
        );
        let dropped = local.take_dropped();
        assert_eq!(dropped.len(), 1);
        drop(dropped);
        assert!(weak_unshared.upgrade().is_none());

        // Clearing settled entries queues remaining unreferenced images.
        local.clear_settled();
        let dropped = local.take_dropped();
        assert_eq!(dropped.len(), 2);
        drop(dropped);
        assert!(weak_replacement.upgrade().is_none());
        drop(shared);
    }

    #[cfg(feature = "visual-capture")]
    #[gpui::test]
    fn processed_image_eviction_drops_unreferenced_atlas_entry(cx: &mut gpui::TestAppContext) {
        use gpui::{prelude::*, px, Bounds, Corners};

        struct PaintOnce(Option<Arc<RenderImage>>);
        impl Render for PaintOnce {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                let image = self.0.take();
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _cx| {
                        if let Some(image) = &image {
                            let rect = Bounds::new(bounds.origin, gpui::size(px(16.0), px(16.0)));
                            let _ = window.paint_image(
                                rect,
                                rect,
                                Corners::default(),
                                image.clone(),
                                0,
                                false,
                            );
                        }
                    },
                )
                .size_full()
            }
        }

        let first = synthetic_render_image(512, 512);
        let first_id = first.id;
        let weak_first = Arc::downgrade(&first);

        let window = cx.add_window(|_, _| PaintOnce(Some(first.clone())));
        cx.update_window(window.into(), |_, window, cx| {
            window.resize(gpui::size(px(64.0), px(64.0)));
            window.draw(cx).clear(cx);
        })
        .unwrap();

        let mut probe = RenderImage::new(vec![Frame::new(RgbaImage::new(1, 1))]);
        probe.id = first_id;
        let in_atlas_before = cx
            .update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap();
        assert!(
            in_atlas_before,
            "painted processed image should be in sprite atlas"
        );

        let mut local = ProcessedImageCache::default();
        local.insert("atlas-evict-0|0|0".to_owned(), Entry::Ready(first));
        for i in 1..6 {
            local.insert(
                format!("atlas-evict-{i}|0|0"),
                Entry::Ready(synthetic_render_image(512, 512)),
            );
        }

        let dropped = local.take_dropped();
        assert_eq!(
            dropped.len(),
            2,
            "evicting two unreferenced processed images should queue both for atlas drop"
        );
        cx.update_window(window.into(), |_, window, cx| {
            super::super::drop_images(dropped, Some(window), cx);
        })
        .unwrap();

        let in_atlas_after = cx
            .update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap();
        assert!(
            weak_first.upgrade().is_none(),
            "evicted processed image Arc should be dropped"
        );
        assert!(
            !in_atlas_after,
            "evicted processed image must be removed from sprite atlas via drop_image"
        );
    }

    #[test]
    fn processed_image_failed_entry_stays_pinned_while_mounted_and_prunes_on_unmount() {
        let mut local = ProcessedImageCache::default();
        let key = "https://images.test/tinted.png|4294901760|0".to_owned();

        local.show(10, Some(key.clone()));
        local.insert(
            key.clone(),
            Entry::Failed(Arc::new(anyhow::anyhow!("transient"))),
        );
        assert_eq!(local.failed_count, 1);

        // While node 10 stays mounted, unrelated node changes must not prune the failed entry.
        local.show(11, Some("other|0|0".to_owned()));
        local.show(11, None);
        assert!(
            local.contains_key(&key),
            "mounted processed image error must stay cached to avoid retry spin-loops"
        );

        // Unmounting node 10 prunes the unpinned failed entry so a remount retries.
        local.show(10, None);
        assert!(
            !local.contains_key(&key),
            "unmounting the last node showing a failed processed image must prune the error"
        );
        assert_eq!(local.failed_count, 0);
    }

    #[test]
    fn processed_image_trim_unpinned_keeps_mounted_and_drops_unpinned() {
        let mut local = ProcessedImageCache::default();
        let mounted_key = "https://images.test/visible.png|0|4".to_owned();
        let cold_key = "https://images.test/cold.png|0|4".to_owned();
        local.show(1, Some(mounted_key.clone()));
        local.insert(
            mounted_key.clone(),
            Entry::Ready(synthetic_render_image(64, 64)),
        );
        let cold_img = synthetic_render_image(64, 64);
        let weak_cold = Arc::downgrade(&cold_img);
        local.insert(cold_key.clone(), Entry::Ready(cold_img));

        local.trim_unpinned();
        let dropped = local.take_dropped();

        assert!(local.contains_key(&mounted_key));
        assert!(!local.contains_key(&cold_key));
        assert_eq!(dropped.len(), 1);
        drop(dropped);
        assert!(weak_cold.upgrade().is_none());
    }
}
