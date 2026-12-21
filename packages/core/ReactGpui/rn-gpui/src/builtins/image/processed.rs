//! Images drawn through the app's own loader rather than GPUI's: a tint or a
//! blur has to be applied to the pixels, and a repeating image needs them to
//! tile.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{App, ImageCacheError, RenderImage, Window};
use image::{imageops, Frame, RgbaImage};

const MAX_PROCESSED_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROCESSED_IMAGE_ENTRIES: usize = 256;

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
    total_bytes: usize,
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
            total_bytes: 0,
            max_bytes,
            max_entries,
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn get(&mut self, key: &str) -> Option<&Entry> {
        let stamp = self.tick();
        let item = self.entries.get_mut(key)?;
        item.used = stamp;
        Some(&item.entry)
    }

    fn insert(&mut self, key: String, entry: Entry) {
        let bytes = entry_bytes(&entry);
        let stamp = self.tick();
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes -= previous.bytes;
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
            }
        }
    }

    fn clear_settled(&mut self) {
        self.entries
            .retain(|_, item| matches!(item.entry, Entry::Loading));
        self.total_bytes = 0;
        self.entries.shrink_to_fit();
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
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

fn render_image_bytes(image: &RenderImage) -> usize {
    let mut total = 0usize;
    for frame in 0..image.frame_count() {
        let size = image.size(frame);
        let width = usize::try_from(size.width.0).unwrap_or(0);
        let height = usize::try_from(size.height.0).unwrap_or(0);
        total = total.saturating_add(width.saturating_mul(height).saturating_mul(4));
    }
    total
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
    _window: &mut Window,
    cx: &mut App,
) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    let key = format!("{uri}|{tint}|{}", blur.to_bits());
    {
        let mut entries = cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match entries.get(&key) {
            Some(Entry::Ready(image)) => return Some(Ok(image.clone())),
            Some(Entry::Failed(error)) => return Some(Err(ImageCacheError::Other(error.clone()))),
            Some(Entry::Loading) => return None,
            None => {
                entries.insert(key.clone(), Entry::Loading);
            }
        }
    }
    let client = cx.http_client();
    let executor = cx.background_executor().clone();
    let uri = uri.to_owned();
    cx.spawn(async move |cx| {
        let loaded = match crate::image_loader::load_bytes(&uri, client).await {
            Ok(bytes) => {
                executor
                    .spawn(async move { process(&bytes, tint, blur) })
                    .await
            }
            Err(error) => Err(anyhow::anyhow!(error)),
        };
        let entry = match loaded {
            Ok(image) => Entry::Ready(image),
            Err(error) => Entry::Failed(Arc::new(error)),
        };
        cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, entry);
        cx.update(|cx| cx.refresh_windows());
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
    fn processed_image_cache_evicts_oldest_entries_past_16mb_limit() {
        let mut guard = cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();

        // Six 1024x1024 RGBA images = 24 MiB total, exceeding the 16 MiB cap.
        for i in 0..6 {
            let key = format!("test-img-{i}");
            guard.insert(key, Entry::Ready(synthetic_render_image(1024, 1024)));
        }

        assert!(
            guard.total_bytes() <= MAX_PROCESSED_IMAGE_BYTES,
            "total bytes {} exceeded 16 MiB cap",
            guard.total_bytes()
        );
        assert!(
            !guard.contains_key("test-img-0"),
            "oldest processed image should have been evicted once cache exceeded 16 MiB"
        );
        assert!(
            !guard.contains_key("test-img-1"),
            "second oldest processed image should have been evicted once cache exceeded 16 MiB"
        );
        assert!(
            guard.contains_key("test-img-5"),
            "most recent processed image should remain cached"
        );
        guard.clear();
    }

    #[test]
    fn processed_image_lru_keeps_recently_accessed_entry() {
        let mut local = ProcessedImageCache::default();
        for i in 0..4 {
            local.insert(
                format!("img-{i}"),
                Entry::Ready(synthetic_render_image(1024, 1024)),
            );
        }
        // Touch img-0 so img-1 becomes the least recently used entry.
        assert!(matches!(local.get("img-0"), Some(Entry::Ready(_))));
        local.insert(
            "img-4".to_owned(),
            Entry::Ready(synthetic_render_image(1024, 1024)),
        );
        assert!(local.contains_key("img-0"));
        assert!(!local.contains_key("img-1"));
        assert_eq!(local.total_bytes(), MAX_PROCESSED_IMAGE_BYTES);
    }
}
