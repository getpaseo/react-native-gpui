//! Bounded LRU cache for decoded `data:` URI images with per-node tracking so
//! unreferenced `RenderImage`s are explicitly dropped from GPUI's sprite atlas.

use std::collections::{hash_map::DefaultHasher, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{App, RenderImage, SvgRenderer, Window};

use super::render_image_bytes;

const MAX_DATA_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DATA_IMAGE_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DataImageKey {
    len: usize,
    hash_a: u64,
    hash_b: u64,
}

impl DataImageKey {
    fn from_data(data: &str) -> Self {
        let mut a = DefaultHasher::new();
        0x517c_c1b7_2722_0a95u64.hash(&mut a);
        data.hash(&mut a);
        let mut b = DefaultHasher::new();
        0x9e37_79b9_7f4a_7c15u64.hash(&mut b);
        data.len().hash(&mut b);
        data.as_bytes().hash(&mut b);
        Self {
            len: data.len(),
            hash_a: a.finish(),
            hash_b: b.finish(),
        }
    }
}

struct CacheEntry {
    image: Arc<RenderImage>,
    bytes: usize,
    used: u64,
}

struct DataImageCache {
    entries: HashMap<DataImageKey, CacheEntry>,
    shown: HashMap<i32, Arc<RenderImage>>,
    dropped: Vec<Arc<RenderImage>>,
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
    clock: u64,
}

impl Default for DataImageCache {
    fn default() -> Self {
        Self::new(MAX_DATA_IMAGE_BYTES, MAX_DATA_IMAGE_ENTRIES)
    }
}

impl DataImageCache {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            shown: HashMap::new(),
            dropped: Vec::new(),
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

    fn queue_if_unreferenced(
        &mut self,
        image: Arc<RenderImage>,
        keep_ptr: Option<*const RenderImage>,
    ) {
        if keep_ptr.is_some_and(|ptr| Arc::as_ptr(&image) == ptr) {
            return;
        }
        if Arc::strong_count(&image) == 1 {
            self.dropped.push(image);
        }
    }

    fn get(&mut self, key: DataImageKey) -> Option<Arc<RenderImage>> {
        let stamp = self.tick();
        let entry = self.entries.get_mut(&key)?;
        entry.used = stamp;
        Some(entry.image.clone())
    }

    fn insert(&mut self, key: DataImageKey, image: Arc<RenderImage>) -> Arc<RenderImage> {
        let bytes = render_image_bytes(&image);
        let stamp = self.tick();
        let new_ptr = Arc::as_ptr(&image);
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes -= previous.bytes;
            self.queue_if_unreferenced(previous.image, Some(new_ptr));
        }
        self.entries.insert(
            key,
            CacheEntry {
                image: image.clone(),
                bytes,
                used: stamp,
            },
        );
        self.total_bytes += bytes;
        self.evict_excess(key);
        image
    }

    fn evict_excess(&mut self, keep_key: DataImageKey) {
        while (self.total_bytes > self.max_bytes || self.entries.len() > self.max_entries)
            && self.entries.len() > 1
        {
            let victim = self
                .entries
                .iter()
                .filter(|(key, _)| **key != keep_key)
                .min_by_key(|(_, item)| item.used)
                .map(|(key, _)| *key);
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes -= removed.bytes;
                self.queue_if_unreferenced(removed.image, None);
            }
        }
    }

    fn remember_shown(&mut self, tag: i32, image: Arc<RenderImage>) {
        let new_ptr = Arc::as_ptr(&image);
        if let Some(previous) = self.shown.insert(tag, image) {
            self.queue_if_unreferenced(previous, Some(new_ptr));
        }
    }

    fn release_shown(&mut self, tag: i32) {
        if let Some(previous) = self.shown.remove(&tag) {
            self.queue_if_unreferenced(previous, None);
        }
    }

    fn release_all_shown(&mut self) {
        let previous: Vec<Arc<RenderImage>> = self.shown.drain().map(|(_, image)| image).collect();
        self.shown.shrink_to_fit();
        for image in previous {
            self.queue_if_unreferenced(image, None);
        }
    }

    fn clear_entries(&mut self) {
        let previous: Vec<CacheEntry> = self.entries.drain().map(|(_, entry)| entry).collect();
        self.total_bytes = 0;
        self.entries.shrink_to_fit();
        for entry in previous {
            self.queue_if_unreferenced(entry.image, None);
        }
    }

    fn take_dropped(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.dropped)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

static CACHE: OnceLock<Mutex<DataImageCache>> = OnceLock::new();

fn cache() -> &'static Mutex<DataImageCache> {
    CACHE.get_or_init(|| Mutex::new(DataImageCache::default()))
}

fn lock_cache() -> std::sync::MutexGuard<'static, DataImageCache> {
    cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn decode_to_render_image(data: &str, renderer: SvgRenderer) -> Option<Arc<RenderImage>> {
    let image = crate::node_view::decode_data_image(data)?;
    image.to_image_data(renderer).ok()
}

/// Returns the cached `RenderImage` for a `data:` URI payload (the substring
/// after `"data:"`), decoding and caching it on first use. When `tag` is given,
/// records it as the node's current `data:` image so replace/unmount can drop
/// unreferenced atlas tiles.
pub(crate) fn image_for(
    data: &str,
    tag: Option<i32>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let key = DataImageKey::from_data(data);
    let (hit, dropped) = {
        let mut guard = lock_cache();
        let hit = guard.get(key);
        if let (Some(tag), Some(image)) = (tag, hit.as_ref()) {
            guard.remember_shown(tag, image.clone());
        }
        (hit, guard.take_dropped())
    };
    super::drop_images(dropped, Some(window), cx);
    if hit.is_some() {
        return hit;
    }

    let decoded = decode_to_render_image(data, cx.svg_renderer())?;
    let (image, dropped) = {
        let mut guard = lock_cache();
        let image = if let Some(existing) = guard.get(key) {
            existing
        } else {
            guard.insert(key, decoded)
        };
        if let Some(tag) = tag {
            guard.remember_shown(tag, image.clone());
        }
        (image, guard.take_dropped())
    };
    super::drop_images(dropped, Some(window), cx);
    Some(image)
}

/// Decodes or fetches a `data:` URI without a `&mut Window` (for placeholder
/// loading closures). Any evicted images are queued for the next flush.
pub(crate) fn image_cached(data: &str, renderer: SvgRenderer) -> Option<Arc<RenderImage>> {
    let key = DataImageKey::from_data(data);
    if let Some(hit) = lock_cache().get(key) {
        return Some(hit);
    }
    let decoded = decode_to_render_image(data, renderer)?;
    let mut guard = lock_cache();
    if let Some(existing) = guard.get(key) {
        return Some(existing);
    }
    Some(guard.insert(key, decoded))
}

/// Releases any `data:` image tracked for `tag` (e.g. when switching to a
/// non-`data:` URI or unmounting the node).
pub(crate) fn release_node(tag: i32, current_window: Option<&mut Window>, cx: &mut App) {
    let dropped = {
        let mut guard = lock_cache();
        guard.release_shown(tag);
        guard.take_dropped()
    };
    super::drop_images(dropped, current_window, cx);
}

/// Releases all per-node tracking and cached entries (e.g. when all surfaces
/// stop on reload).
pub(crate) fn release_all(cx: &mut App) {
    let dropped = {
        let mut guard = lock_cache();
        guard.release_all_shown();
        guard.clear_entries();
        guard.take_dropped()
    };
    super::drop_images(dropped, None, cx);
}

/// Clears cached `data:` entries on OS memory pressure; unreferenced images are
/// queued for atlas drop on the next main-thread flush.
pub(crate) fn clear_cache() {
    if let Some(cache) = CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_entries();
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

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Frame, RgbaImage};

    fn synthetic(side: u32) -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![Frame::new(RgbaImage::new(
            side, side,
        ))]))
    }

    #[test]
    fn repeated_lookup_reuses_same_image_id() {
        let mut cache = DataImageCache::new(1 << 20, 16);
        let key = DataImageKey::from_data("image/png;base64,AAAA");
        let first = synthetic(10);
        let first_id = first.id;
        cache.insert(key, first);

        let hit_a = cache.get(key).expect("cached");
        let hit_b = cache.get(key).expect("cached");
        assert_eq!(hit_a.id, first_id);
        assert_eq!(hit_b.id, first_id);
        assert!(Arc::ptr_eq(&hit_a, &hit_b));
        assert!(cache.take_dropped().is_empty());
    }

    #[test]
    fn lru_eviction_queues_unreferenced_image_and_skips_mounted_node() {
        // Each 10x10 RGBA image is 400 B; 900 B budget holds two.
        let mut cache = DataImageCache::new(900, 16);
        let k1 = DataImageKey::from_data("image/png;base64,1");
        let k2 = DataImageKey::from_data("image/png;base64,2");
        let k3 = DataImageKey::from_data("image/png;base64,3");
        let k4 = DataImageKey::from_data("image/png;base64,4");

        let img1 = synthetic(10);
        let weak1 = Arc::downgrade(&img1);
        cache.insert(k1, img1.clone());
        // Node 100 is actively displaying img1.
        cache.remember_shown(100, img1);

        let img2 = synthetic(10);
        let weak2 = Arc::downgrade(&img2);
        cache.insert(k2, img2);

        // Inserting k3 evicts k1 from LRU, but node 100 still holds it -> not queued yet.
        cache.insert(k3, synthetic(10));
        assert_eq!(cache.len(), 2);
        assert!(cache.total_bytes() <= 900);
        assert!(cache.take_dropped().is_empty());
        assert!(weak1.upgrade().is_some());

        // Inserting k4 evicts k2 which has no node holder -> queued immediately!
        cache.insert(k4, synthetic(10));
        let dropped = cache.take_dropped();
        assert_eq!(dropped.len(), 1);
        drop(dropped);
        assert!(weak2.upgrade().is_none());

        // Unmounting node 100 releases the last strong ref to img1 -> queued!
        cache.release_shown(100);
        let dropped = cache.take_dropped();
        assert_eq!(dropped.len(), 1);
        drop(dropped);
        assert!(weak1.upgrade().is_none());
    }

    #[test]
    fn shared_data_image_across_two_nodes_drops_only_after_last_unmount() {
        let mut cache = DataImageCache::new(900, 16);
        let key = DataImageKey::from_data("image/png;base64,shared");
        let img = synthetic(10);
        let weak = Arc::downgrade(&img);
        cache.insert(key, img.clone());
        cache.remember_shown(1, img.clone());
        cache.remember_shown(2, img);

        // Evict from cache while both nodes still hold it.
        cache.clear_entries();
        assert!(cache.take_dropped().is_empty());

        // First node unmounts: node 2 still holds it -> no drop yet.
        cache.release_shown(1);
        assert!(cache.take_dropped().is_empty());
        assert!(weak.upgrade().is_some());

        // Second node unmounts: last reference released -> queued for atlas drop.
        cache.release_shown(2);
        let dropped = cache.take_dropped();
        assert_eq!(dropped.len(), 1);
        drop(dropped);
        assert!(weak.upgrade().is_none());
    }

    #[cfg(feature = "visual-capture")]
    #[gpui::test]
    fn evicted_and_unmounted_data_uri_image_drops_atlas_entry(cx: &mut gpui::TestAppContext) {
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

        let img = synthetic(16);
        let img_id = img.id;
        let weak = Arc::downgrade(&img);
        let window = cx.add_window(|_, _| PaintOnce(Some(img.clone())));
        cx.update_window(window.into(), |_, window, cx| {
            window.resize(gpui::size(px(64.0), px(64.0)));
            window.draw(cx).clear(cx);
        })
        .unwrap();

        let mut probe = RenderImage::new(vec![Frame::new(RgbaImage::new(1, 1))]);
        probe.id = img_id;
        let in_atlas_before = cx
            .update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap();
        assert!(
            in_atlas_before,
            "painted data: URI image should be in atlas"
        );

        let mut local = DataImageCache::default();
        let key = DataImageKey::from_data("image/png;base64,atlas-test");
        local.insert(key, img.clone());
        local.remember_shown(1, img);

        // Clearing cache entries while node 1 is still mounted keeps the atlas tile.
        local.clear_entries();
        let dropped = local.take_dropped();
        assert!(dropped.is_empty());
        cx.update_window(window.into(), |_, window, cx| {
            super::super::drop_images(dropped, Some(window), cx);
        })
        .unwrap();
        let in_atlas_while_mounted = cx
            .update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap();
        assert!(
            in_atlas_while_mounted,
            "data: URI image held by a mounted node must stay in atlas until unmounted"
        );

        // Unmounting node 1 releases the last strong ref and drops its atlas tile.
        local.release_shown(1);
        let dropped = local.take_dropped();
        assert_eq!(dropped.len(), 1);
        cx.update_window(window.into(), |_, window, cx| {
            super::super::drop_images(dropped, Some(window), cx);
        })
        .unwrap();
        let in_atlas_after_unmount = cx
            .update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap();
        assert!(weak.upgrade().is_none());
        assert!(
            !in_atlas_after_unmount,
            "unmounting the last node holding an evicted data: URI image must drop its atlas entry"
        );
    }
}
