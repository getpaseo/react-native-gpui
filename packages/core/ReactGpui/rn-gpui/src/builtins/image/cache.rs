//! Shared bounded LRU `gpui::ImageCache` for `gpui::img(...)` resources.
//!
//! Without an explicit `ImageCache`, `gpui::img` falls back to GPUI's global
//! `Window::asset_cache`, which retains decoded `RenderImage`s and their sprite
//! atlas tiles forever. This cache bounds retained images by the image data they
//! hold in memory and by entry count, and calls `cx.drop_image(...)` on
//! eviction, clear, and app release.
//!
//! What a mounted `<Image>` shows is never evicted, even past the limits:
//! evicting it would fetch it again on the next frame and evict another.

use std::collections::{HashMap, HashSet};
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
    failed: bool,
    used: u64,
}

pub(crate) struct BoundedImageCache {
    entries: HashMap<Resource, CacheEntry>,
    unaccounted: Vec<Resource>,
    /// What each mounted node shows, by node tag.
    mounted: HashMap<i32, Vec<Resource>>,
    total_bytes: usize,
    failed_count: usize,
    max_bytes: usize,
    max_entries: usize,
    clock: u64,
}

/// Restores `App::http_client` even if `ImageCacheItem::new` unwinds.
struct HttpClientRestoreGuard<'a> {
    cx: &'a mut App,
    original: Option<Arc<dyn gpui::http_client::HttpClient>>,
}

impl Drop for HttpClientRestoreGuard<'_> {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            self.cx.set_http_client(original);
        }
    }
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
            mounted: HashMap::new(),
            total_bytes: 0,
            failed_count: 0,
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
                    if !entry.failed {
                        entry.failed = true;
                        self.failed_count += 1;
                    }
                    if let Resource::Uri(uri) = &resource {
                        crate::image_loader::remove_cached_bytes(uri.as_ref());
                    }
                }
                None => {
                    remaining.push(resource);
                }
            }
        }
        self.unaccounted = remaining;
    }

    /// Drops settled `Err(_)` entries that are not currently pinned by any
    /// mounted `<Image>` node. Keeping errors while a node stays mounted avoids
    /// per-frame retry spin-loops for broken URLs, while pruning unpinned errors
    /// prevents transient failures from poisoning later remounts or navigations.
    fn prune_unpinned_errors(&mut self) {
        if self.failed_count == 0 && self.unaccounted.is_empty() {
            return;
        }
        self.refresh_unaccounted();
        if self.failed_count == 0 {
            return;
        }
        let pinned: HashSet<&Resource> = self.mounted.values().flatten().collect();
        let stale_errors: Vec<Resource> = self
            .entries
            .iter()
            .filter(|(resource, entry)| entry.failed && !pinned.contains(resource))
            .map(|(resource, _)| resource.clone())
            .collect();
        if stale_errors.is_empty() {
            return;
        }
        for resource in stale_errors {
            if let Some(removed) = self.entries.remove(&resource) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                if removed.failed {
                    self.failed_count = self.failed_count.saturating_sub(1);
                }
                if let Resource::Uri(uri) = &resource {
                    crate::image_loader::remove_cached_bytes(uri.as_ref());
                }
            }
        }
        self.unaccounted
            .retain(|resource| self.entries.contains_key(resource));
    }

    /// Records what the node `tag` now shows, replacing what it showed before.
    /// An empty list releases the node.
    pub(crate) fn show(
        &mut self,
        tag: i32,
        resources: Vec<Resource>,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        if self.mounted.get(&tag).map_or(&[][..], Vec::as_slice) == resources {
            return;
        }
        // Drop any error entries that finished while unmounted before pinning
        // newly mounted resources, so remounting retries instead of re-pinning
        // a stale error.
        self.prune_unpinned_errors();
        let previous = if resources.is_empty() {
            self.mounted.remove(&tag)
        } else {
            self.mounted.insert(tag, resources)
        };
        if previous.is_some() {
            self.refresh_unaccounted();
            self.prune_unpinned_errors();
            self.evict_excess(None, window, cx);
        }
    }

    fn over_limits(&self) -> bool {
        self.total_bytes > self.max_bytes || self.entries.len() > self.max_entries
    }

    fn evict_excess(
        &mut self,
        keep: Option<&Resource>,
        mut window: Option<&mut Window>,
        cx: &mut App,
    ) {
        if !self.over_limits() {
            return;
        }
        let pinned: HashSet<Resource> = self.mounted.values().flatten().cloned().collect();
        while self.over_limits() {
            // Prefer evicting settled entries so in-flight loads are not cancelled
            // while settled entries can free memory.
            let victim = self
                .entries
                .iter()
                .filter(|(resource, entry)| {
                    Some(*resource) != keep
                        && !pinned.contains(*resource)
                        && entry.item.get().is_some()
                })
                .min_by_key(|(_, entry)| entry.used)
                .map(|(resource, _)| resource.clone());
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                if removed.failed {
                    self.failed_count = self.failed_count.saturating_sub(1);
                }
                let image = removed.item.get().and_then(Result::ok);
                drop(removed);
                if let Some(image) = image {
                    cx.drop_image(image, window.as_deref_mut());
                }
            }
        }
    }

    pub(crate) fn clear(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        let drained: Vec<CacheEntry> = self.entries.drain().map(|(_, entry)| entry).collect();
        self.unaccounted.clear();
        self.mounted.clear();
        self.total_bytes = 0;
        self.failed_count = 0;
        self.entries.shrink_to_fit();
        for entry in drained {
            let image = entry.item.get().and_then(Result::ok);
            drop(entry);
            if let Some(image) = image {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
    }

    /// Replaces the shared cache with one that has its own limits.
    #[cfg(test)]
    pub(super) fn install_shared(
        max_bytes: usize,
        max_entries: usize,
        cx: &mut App,
    ) -> Entity<Self> {
        let cache = Self::with_limits(max_bytes, max_entries, cx);
        cx.set_global(SharedImageCacheGlobal(cache.clone()));
        cache
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(super) fn image_id(&self, resource: &Resource) -> Option<gpui::ImageId> {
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
            let item = if matches!(resource, Resource::Uri(_)) {
                let original = cx.http_client();
                let shared = crate::image_loader::shared_http_client(original.clone());
                cx.set_http_client(shared);
                let guard = HttpClientRestoreGuard {
                    cx,
                    original: Some(original),
                };
                ImageCacheItem::new(resource, guard.cx)
            } else {
                ImageCacheItem::new(resource, cx)
            };
            self.entries.insert(
                resource.clone(),
                CacheEntry {
                    item,
                    bytes: 0,
                    bytes_accounted: false,
                    failed: false,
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
                        if !entry.failed {
                            entry.failed = true;
                            self.failed_count += 1;
                        }
                        if let Resource::Uri(uri) = resource {
                            crate::image_loader::remove_cached_bytes(uri.as_ref());
                        }
                    }
                    None => {}
                }
            }
            result
        };
        self.evict_excess(Some(resource), Some(window), cx);
        result
    }
}

/// Releases what a removed node showed from the shared cache.
pub(crate) fn release_node(tag: i32, cx: &mut App) {
    let Some(cache) = cx
        .try_global::<SharedImageCacheGlobal>()
        .map(|global| global.0.clone())
    else {
        return;
    };
    cache.update(cx, |cache, cx| cache.show(tag, Vec::new(), None, cx));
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

/// Runs a bounded number of tasks, so that images evicting and reloading each
/// other fail a test instead of never parking.
#[cfg(all(test, feature = "visual-capture"))]
pub(super) fn settle(cx: &mut gpui::TestAppContext) {
    for _ in 0..500 {
        if !cx.executor().tick() {
            break;
        }
    }
}

#[cfg(all(test, feature = "visual-capture"))]
mod tests {
    use super::*;
    use gpui::http_client::{FakeHttpClient, Response};
    use gpui::{div, prelude::*, px, TestAppContext};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    struct RemoteImagesView {
        urls: Vec<String>,
        cache: Entity<BoundedImageCache>,
    }

    impl Render for RemoteImagesView {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div().size_full().children(self.urls.iter().map(|url| {
                gpui::img(url.clone())
                    .image_cache(&self.cache)
                    .w(px(32.0))
                    .h(px(32.0))
            }))
        }
    }

    #[gpui::test]
    fn large_images_are_charged_what_they_hold_and_are_not_refetched(cx: &mut TestAppContext) {
        // Above the size GPUI keeps encoded: 4.8 MB each as pixels, so two of
        // them only fit the budget when charged by their encoded bytes.
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(1200, 1000, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let encoded = encoded.into_inner();
        let fetches = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let (encoded, fetches) = (encoded.clone(), fetches.clone());
            move |_| {
                fetches.fetch_add(1, Ordering::SeqCst);
                let body = encoded.clone();
                async move { Ok(Response::builder().status(200).body(body.into()).unwrap()) }
            }
        });
        cx.update(|cx| cx.set_http_client(client));
        let cache = cx.update(|cx| BoundedImageCache::with_limits(8 * 1024 * 1024, 16, cx));
        let urls = vec![
            "https://images.test/first.png".to_owned(),
            "https://images.test/second.png".to_owned(),
        ];
        let window = cx.add_window(|_, _| RemoteImagesView {
            urls: urls.clone(),
            cache: cache.clone(),
        });

        let mut ids = Vec::new();
        for _ in 0..6 {
            window.update(cx, |_, _, cx| cx.notify()).unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            settle(cx);
            ids.push(cache.read_with(cx, |cache, _| {
                urls.iter()
                    .map(|url| cache.image_id(&Resource::Uri(url.clone().into())))
                    .collect::<Vec<_>>()
            }));
        }

        assert_eq!(
            fetches.load(Ordering::SeqCst),
            2,
            "images were fetched again"
        );
        let loaded = ids.last().unwrap();
        assert!(loaded.iter().all(Option::is_some), "not cached: {loaded:?}");
        assert_eq!(
            &ids[ids.len() - 3],
            loaded,
            "image ids changed across redraws"
        );
        assert_eq!(
            cache.read_with(cx, |cache, _| cache.total_bytes()),
            encoded.len() * 2
        );
    }

    fn small_png_bytes() -> Vec<u8> {
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 128, 255, 255]))
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        encoded.into_inner()
    }

    #[gpui::test]
    fn transient_error_retries_after_unmount_remount_without_mounted_spin_loop(
        cx: &mut TestAppContext,
    ) {
        let png = small_png_bytes();
        let fetches = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let (png, fetches) = (png.clone(), fetches.clone());
            move |_| {
                let attempt = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                let body = png.clone();
                async move {
                    if attempt == 1 {
                        Err(anyhow::anyhow!("transient EMFILE error"))
                    } else {
                        Ok(Response::builder().status(200).body(body.into()).unwrap())
                    }
                }
            }
        });
        cx.update(|cx| cx.set_http_client(client));
        let cache = cx.update(|cx| BoundedImageCache::with_limits(8 * 1024 * 1024, 16, cx));
        let url = "https://images.test/transient-retry.png".to_owned();
        let resource = Resource::Uri(url.clone().into());

        let window = cx.add_window(|_, _| RemoteImagesView {
            urls: vec![url.clone()],
            cache: cache.clone(),
        });

        let draw = |cx: &mut TestAppContext| {
            window.update(cx, |_, _, cx| cx.notify()).unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            settle(cx);
        };

        // Mount node 42 showing `url`: first load fails transiently.
        cache.update(cx, |cache, cx| {
            cache.show(42, vec![resource.clone()], None, cx);
        });
        draw(cx);
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert!(
            cache
                .read_with(cx, |cache, _| cache.image_id(&resource))
                .is_none(),
            "failed image must not have a loaded image id"
        );

        // Stay mounted across multiple redraws: must NOT spin-loop retries.
        for _ in 0..5 {
            draw(cx);
        }
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "mounted node with failed image must not spin-loop retries across frames"
        );

        // Unmount node 42.
        window.update(cx, |view, _, _| view.urls.clear()).unwrap();
        cache.update(cx, |cache, cx| {
            cache.show(42, Vec::new(), None, cx);
        });
        draw(cx);

        // Remount as node 43 with the same URL: must retry and succeed.
        window
            .update(cx, |view, _, _| view.urls.push(url.clone()))
            .unwrap();
        cache.update(cx, |cache, cx| {
            cache.show(43, vec![resource.clone()], None, cx);
        });
        draw(cx);
        draw(cx);

        assert_eq!(
            fetches.load(Ordering::SeqCst),
            2,
            "unmount + remount must retry a previously failed URL instead of keeping it permanently poisoned"
        );
        assert!(
            cache
                .read_with(cx, |cache, _| cache.image_id(&resource))
                .is_some(),
            "retried image must now be cached and ready to paint"
        );
    }

    #[gpui::test]
    fn image_loader_and_bounded_image_cache_coalesce_to_one_upstream_request(
        cx: &mut TestAppContext,
    ) {
        let png = small_png_bytes();
        let fetches = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let client = FakeHttpClient::create({
            let (png, fetches, release_rx) = (png.clone(), fetches.clone(), release_rx.clone());
            move |_| {
                fetches.fetch_add(1, Ordering::SeqCst);
                let rx = release_rx.lock().unwrap().take();
                let body = png.clone();
                async move {
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(Response::builder().status(200).body(body.into()).unwrap())
                }
            }
        });
        cx.update(|cx| cx.set_http_client(client.clone()));
        let cache = cx.update(|cx| BoundedImageCache::with_limits(8 * 1024 * 1024, 16, cx));
        let url = "https://images.test/cross-pipeline-coalesce.png".to_owned();
        let resource = Resource::Uri(url.clone().into());

        // Pipeline 1 (Fabric ImageManager -> image_loader::load_bytes) starts first.
        let loader_task = cx.background_executor.spawn({
            let url = url.clone();
            let client = client.clone();
            async move { crate::image_loader::load_bytes(&url, client).await }
        });
        cx.executor().tick();

        // Pipeline 2 (GPUI ImageAssetLoader via BoundedImageCache) starts while Pipeline 1 is in flight.
        let window = cx.add_window(|_, _| RemoteImagesView {
            urls: vec![url.clone()],
            cache: cache.clone(),
        });
        cache.update(cx, |cache, cx| {
            cache.show(77, vec![resource.clone()], None, cx);
        });
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.executor().tick();

        // Release the single upstream response and settle both pipelines.
        let _ = release_tx.send(());
        settle(cx);
        window.update(cx, |_, _, cx| cx.notify()).unwrap();
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        settle(cx);

        let loaded_bytes =
            futures::executor::block_on(loader_task).expect("image_loader succeeded");
        assert_eq!(loaded_bytes, png);
        assert!(
            cache
                .read_with(cx, |cache, _| cache.image_id(&resource))
                .is_some(),
            "BoundedImageCache must resolve the image from the shared coalesced fetch"
        );
        assert_eq!(
            fetches.load(Ordering::SeqCst),
            1,
            "Fabric image_loader and GPUI BoundedImageCache must share 1 upstream HTTP request"
        );
    }

    #[gpui::test]
    fn error_settling_while_unmounted_does_not_poison_remount(cx: &mut TestAppContext) {
        let png = small_png_bytes();
        let fetches = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
        let client = FakeHttpClient::create({
            let (png, fetches, release_rx) = (png.clone(), fetches.clone(), release_rx.clone());
            move |_| {
                let attempt = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                let rx = if attempt == 1 {
                    release_rx.lock().unwrap().take()
                } else {
                    None
                };
                let body = png.clone();
                async move {
                    if let Some(rx) = rx {
                        let _ = rx.await;
                        Err(anyhow::anyhow!("late transient error after unmount"))
                    } else {
                        Ok(Response::builder().status(200).body(body.into()).unwrap())
                    }
                }
            }
        });
        cx.update(|cx| cx.set_http_client(client));
        let cache = cx.update(|cx| BoundedImageCache::with_limits(8 * 1024 * 1024, 16, cx));
        let url = "https://images.test/late-error-unmount.png".to_owned();
        let resource = Resource::Uri(url.clone().into());

        let window = cx.add_window(|_, _| RemoteImagesView {
            urls: vec![url.clone()],
            cache: cache.clone(),
        });

        // Mount node 81 and start loading.
        cache.update(cx, |cache, cx| {
            cache.show(81, vec![resource.clone()], None, cx);
        });
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.executor().tick();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Unmount BEFORE the in-flight load finishes.
        window.update(cx, |view, _, _| view.urls.clear()).unwrap();
        cache.update(cx, |cache, cx| {
            cache.show(81, Vec::new(), None, cx);
        });

        // Now let the first load fail while unmounted.
        let _ = release_tx.send(());
        settle(cx);

        // Remount as node 82: the stale unmounted error must be pruned before pinning.
        window
            .update(cx, |view, _, _| view.urls.push(url.clone()))
            .unwrap();
        cache.update(cx, |cache, cx| {
            cache.show(82, vec![resource.clone()], None, cx);
        });
        for _ in 0..2 {
            window.update(cx, |_, _, cx| cx.notify()).unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            settle(cx);
        }

        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        assert!(
            cache
                .read_with(cx, |cache, _| cache.image_id(&resource))
                .is_some(),
            "remount must recover after an error that settled while unmounted"
        );
    }

    #[gpui::test]
    fn invalid_200_ok_body_recovers_after_unmount_remount(cx: &mut TestAppContext) {
        let png = small_png_bytes();
        let fetches = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let (png, fetches) = (png.clone(), fetches.clone());
            move |_| {
                let attempt = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                let body = png.clone();
                async move {
                    if attempt == 1 {
                        // Captive-portal / proxy glitch: HTTP 200 OK with non-image HTML.
                        Ok(Response::builder()
                            .status(200)
                            .body(b"<html>temporary proxy error</html>".to_vec().into())
                            .unwrap())
                    } else {
                        Ok(Response::builder().status(200).body(body.into()).unwrap())
                    }
                }
            }
        });
        cx.update(|cx| cx.set_http_client(client));
        let cache = cx.update(|cx| BoundedImageCache::with_limits(8 * 1024 * 1024, 16, cx));
        let url = "https://images.test/invalid-200-ok-recovery.png".to_owned();
        let resource = Resource::Uri(url.clone().into());

        let window = cx.add_window(|_, _| RemoteImagesView {
            urls: vec![url.clone()],
            cache: cache.clone(),
        });
        let draw = |cx: &mut TestAppContext| {
            window.update(cx, |_, _, cx| cx.notify()).unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            settle(cx);
        };

        // First mount gets HTTP 200 OK HTML -> decode fails.
        cache.update(cx, |cache, cx| {
            cache.show(91, vec![resource.clone()], None, cx);
        });
        draw(cx);
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert!(cache
            .read_with(cx, |cache, _| cache.image_id(&resource))
            .is_none());

        // Stays mounted without spin-loop.
        for _ in 0..3 {
            draw(cx);
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Unmount + remount must evict the bad cached bytes and fetch fresh valid PNG.
        window.update(cx, |view, _, _| view.urls.clear()).unwrap();
        cache.update(cx, |cache, cx| {
            cache.show(91, Vec::new(), None, cx);
        });
        assert!(
            crate::image_loader::cached_bytes(&url).is_none(),
            "corrupt 200 OK body must be evicted from IMAGE_BYTES on decode failure/unmount"
        );

        window
            .update(cx, |view, _, _| view.urls.push(url.clone()))
            .unwrap();
        cache.update(cx, |cache, cx| {
            cache.show(92, vec![resource.clone()], None, cx);
        });
        draw(cx);
        draw(cx);

        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        assert!(
            cache
                .read_with(cx, |cache, _| cache.image_id(&resource))
                .is_some(),
            "remount must recover after a transient 200 OK invalid-image body"
        );
    }
}
