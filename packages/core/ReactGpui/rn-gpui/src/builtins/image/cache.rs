//! Shared bounded LRU `gpui::ImageCache` for `gpui::img(...)` resources.
//!
//! Without an explicit `ImageCache`, `gpui::img` falls back to GPUI's global
//! `Window::asset_cache`, which retains decoded `RenderImage`s and their sprite
//! atlas tiles forever. This cache bounds retained images by decoded pixel
//! bytes and entry count and calls `cx.drop_image(...)` on eviction, clear, and
//! app release.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    App, AppContext, Entity, Global, ImageCache, ImageCacheError, ImageCacheItem, RenderImage,
    Resource, Window,
};

use super::render_image_bytes;

pub(crate) const DEFAULT_IMAGE_CACHE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const DEFAULT_IMAGE_CACHE_ENTRIES: usize = 512;

struct CacheEntry {
    item: ImageCacheItem,
    bytes: usize,
    bytes_accounted: bool,
    used: u64,
}

pub(crate) struct BoundedImageCache {
    entries: HashMap<Resource, CacheEntry>,
    unaccounted: Vec<Resource>,
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
    clock: u64,
}

struct SharedImageCacheGlobal(Entity<BoundedImageCache>);
impl Global for SharedImageCacheGlobal {}

impl BoundedImageCache {
    pub(crate) fn new(cx: &mut App) -> Entity<Self> {
        Self::with_limits(DEFAULT_IMAGE_CACHE_BYTES, DEFAULT_IMAGE_CACHE_ENTRIES, cx)
    }

    pub(crate) fn with_limits(max_bytes: usize, max_entries: usize, cx: &mut App) -> Entity<Self> {
        let entity = cx.new(|_| Self {
            entries: HashMap::new(),
            unaccounted: Vec::new(),
            total_bytes: 0,
            max_bytes,
            max_entries,
            clock: 0,
        });
        cx.observe_release(&entity, |cache, cx| {
            cache.clear(None, cx);
        })
        .detach();
        entity
    }

    pub(crate) fn shared(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<SharedImageCacheGlobal>() {
            return global.0.clone();
        }
        let cache = Self::new(cx);
        cx.set_global(SharedImageCacheGlobal(cache.clone()));
        cache
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn refresh_unaccounted(&mut self) {
        let mut remaining = Vec::new();
        for resource in std::mem::take(&mut self.unaccounted) {
            let Some(entry) = self.entries.get_mut(&resource) else {
                continue;
            };
            if entry.bytes_accounted {
                continue;
            }
            match entry.item.get() {
                Some(Ok(image)) => {
                    let bytes = render_image_bytes(&image);
                    entry.bytes = bytes;
                    entry.bytes_accounted = true;
                    self.total_bytes = self.total_bytes.saturating_add(bytes);
                }
                Some(Err(_)) => {
                    entry.bytes = 0;
                    entry.bytes_accounted = true;
                }
                None => {
                    remaining.push(resource);
                }
            }
        }
        self.unaccounted = remaining;
    }

    fn evict_excess(&mut self, keep: &Resource, window: &mut Window, cx: &mut App) {
        while (self.total_bytes > self.max_bytes || self.entries.len() > self.max_entries)
            && self.entries.len() > 1
        {
            // Prefer evicting settled entries so in-flight loads are not cancelled
            // while settled entries can free memory.
            let victim = self
                .entries
                .iter()
                .filter(|(resource, entry)| *resource != keep && entry.item.get().is_some())
                .min_by_key(|(_, entry)| entry.used)
                .map(|(resource, _)| resource.clone());
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                let image = removed.item.get().and_then(Result::ok);
                drop(removed);
                if let Some(image) = image {
                    cx.drop_image(image, Some(window));
                }
            }
        }
    }

    pub(crate) fn clear(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        let drained: Vec<CacheEntry> = self.entries.drain().map(|(_, entry)| entry).collect();
        self.unaccounted.clear();
        self.total_bytes = 0;
        self.entries.shrink_to_fit();
        for entry in drained {
            let image = entry.item.get().and_then(Result::ok);
            drop(entry);
            if let Some(image) = image {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    fn image_id(&self, resource: &Resource) -> Option<gpui::ImageId> {
        self.entries
            .get(resource)
            .and_then(|entry| entry.item.get())
            .and_then(Result::ok)
            .map(|image| image.id)
    }
}

impl ImageCache for BoundedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.refresh_unaccounted();
        let stamp = self.tick();
        if !self.entries.contains_key(resource) {
            let item = ImageCacheItem::new(resource, cx);
            self.entries.insert(
                resource.clone(),
                CacheEntry {
                    item,
                    bytes: 0,
                    bytes_accounted: false,
                    used: stamp,
                },
            );
            self.unaccounted.push(resource.clone());
        }
        let result = {
            let entry = self
                .entries
                .get_mut(resource)
                .expect("cache entry inserted above");
            entry.used = stamp;
            let result = entry.item.use_image(window);
            if !entry.bytes_accounted {
                match &result {
                    Some(Ok(image)) => {
                        let bytes = render_image_bytes(image);
                        entry.bytes = bytes;
                        entry.bytes_accounted = true;
                        self.total_bytes = self.total_bytes.saturating_add(bytes);
                    }
                    Some(Err(_)) => {
                        entry.bytes = 0;
                        entry.bytes_accounted = true;
                    }
                    None => {}
                }
            }
            result
        };
        self.evict_excess(resource, window, cx);
        result
    }
}

pub(crate) fn clear_shared(cx: &mut App) {
    let Some(cache) = cx
        .try_global::<SharedImageCacheGlobal>()
        .map(|global| global.0.clone())
    else {
        return;
    };
    cache.update(cx, |cache, cx| cache.clear(None, cx));
}

#[cfg(all(test, feature = "visual-capture"))]
mod tests {
    use super::*;
    use gpui::{div, prelude::*, px, TestAppContext};
    use std::path::PathBuf;

    struct CachedImgView {
        path: PathBuf,
        cache: Entity<BoundedImageCache>,
    }

    impl Render for CachedImgView {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div().size_full().child(
                gpui::img(self.path.clone())
                    .image_cache(&self.cache)
                    .w(px(32.0))
                    .h(px(32.0)),
            )
        }
    }

    fn write_png(name: &str, side: u32, color: [u8; 4]) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rn-gpui-cache-{}-{name}.png", std::process::id()));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(side, side, image::Rgba(color))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&path, bytes.into_inner()).unwrap();
        path
    }

    #[gpui::test]
    fn bounded_image_cache_evicts_oldest_past_budget_and_drops_atlas_entry(
        cx: &mut TestAppContext,
    ) {
        // Each 32x32 RGBA image is 4,096 B; a 9,000 B budget holds two images.
        let cache = cx.update(|cx| BoundedImageCache::with_limits(9_000, 16, cx));
        let p1 = write_png("evict-1", 32, [255, 0, 0, 255]);
        let p2 = write_png("evict-2", 32, [0, 255, 0, 255]);
        let p3 = write_png("evict-3", 32, [0, 0, 255, 255]);

        let window = cx.add_window(|_, _| CachedImgView {
            path: p1.clone(),
            cache: cache.clone(),
        });
        let draw_path = |cx: &mut TestAppContext, path: &PathBuf| {
            window
                .update(cx, |view, _window, cx| {
                    view.path = path.clone();
                    cx.notify();
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                window.resize(gpui::size(px(64.0), px(64.0)));
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
        };

        draw_path(cx, &p1);
        let r1 = Resource::Path(p1.clone().into());
        let id1 = cache
            .read_with(cx, |cache, _| cache.image_id(&r1))
            .expect("first image loaded into bounded cache");
        let mut probe1 = RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
        probe1.id = id1;
        let in_atlas_before = window
            .update(cx, |_, window, _| window.has_image_atlas_entry(&probe1))
            .unwrap();
        assert!(in_atlas_before, "first image should be uploaded to atlas");

        draw_path(cx, &p2);
        draw_path(cx, &p3);

        let r2 = Resource::Path(p2.clone().into());
        let r3 = Resource::Path(p3.clone().into());
        let (len, total_bytes, has_r1, id2, id3) = cache.read_with(cx, |cache, _| {
            (
                cache.len(),
                cache.total_bytes(),
                cache.image_id(&r1).is_some(),
                cache.image_id(&r2),
                cache.image_id(&r3),
            )
        });
        let in_atlas_after = window
            .update(cx, |_, window, _| window.has_image_atlas_entry(&probe1))
            .unwrap();

        let _ = std::fs::remove_file(&p1);
        let _ = std::fs::remove_file(&p2);
        let _ = std::fs::remove_file(&p3);

        assert_eq!(len, 2);
        assert!(total_bytes <= 9_000);
        assert!(!has_r1, "oldest image should be evicted from bounded cache");
        assert!(id2.is_some(), "second image should remain cached");
        assert!(id3.is_some(), "newest image should remain cached");
        assert!(
            !in_atlas_after,
            "evicted image must be dropped from sprite atlas via cx.drop_image"
        );
    }
}
