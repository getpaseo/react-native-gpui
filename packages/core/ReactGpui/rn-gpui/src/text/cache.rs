//! Bounded text caches shared across layout and paint.
//!
//! Shaped paragraphs stay in a byte-accurate LRU cache, while a small pool of
//! shared `gpui::WindowTextSystem` instances keeps recent unwrapped lines alive
//! across resize drags without allocating one text system per paragraph.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

pub(super) const MAX_PARAGRAPH_ENTRIES: usize = 2_048;
pub(super) const MAX_PARAGRAPH_BYTES: usize = 12 << 20;

pub(super) const MAX_UNCLAMPED_SHAPER_BYTES: usize = 3 << 20;
pub(super) const MAX_CLAMPED_SHAPER_BYTES: usize = 1 << 20;
pub(super) const MAX_CLAMPED_SHAPERS: usize = 4;

/// Baseline memory footprint of a `gpui::WindowTextSystem` and its internal
/// layout/shaping maps before adding cached lines.
const WINDOW_TEXT_SYSTEM_OVERHEAD_BYTES: usize = 8 * 1024;
/// Approximate overhead of one cached wrapped layout entry inside GPUI's
/// `LineLayoutCache::wrapped_lines` (`Arc<CacheKey>` + `WrappedLineLayout`).
const WRAP_ENTRY_OVERHEAD_BYTES: usize = 192;

struct Entry<K, V> {
    key: K,
    value: V,
    used: AtomicU64,
    bytes: usize,
}

/// A hash-bucketed LRU bounded by entry count and byte budget.
///
/// Lookups take a precomputed hash and predicate, so cache hits do not allocate
/// or clone keys. Reads require only a shared borrow so concurrent readers
/// behind an `RwLock` do not serialize on each other.
pub(super) struct Lru<K, V> {
    buckets: HashMap<u64, Vec<Entry<K, V>>>,
    len: usize,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    clock: AtomicU64,
}

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Self {
            buckets: HashMap::new(),
            len: 0,
            bytes: 0,
            max_entries: MAX_PARAGRAPH_ENTRIES,
            max_bytes: MAX_PARAGRAPH_BYTES,
            clock: AtomicU64::new(0),
        }
    }
}

impl<K, V: Clone> Lru<K, V> {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) fn get_by(&self, hash: u64, mut matches: impl FnMut(&K) -> bool) -> Option<V> {
        let bucket = self.buckets.get(&hash)?;
        let entry = bucket.iter().find(|entry| matches(&entry.key))?;
        entry.used.store(self.tick(), Ordering::Relaxed);
        Some(entry.value.clone())
    }

    pub(super) fn insert(&mut self, hash: u64, key: K, value: V, bytes: usize)
    where
        K: PartialEq,
    {
        if bytes > self.max_bytes || self.max_entries == 0 {
            return;
        }
        let stamp = self.tick();
        let bucket = self.buckets.entry(hash).or_default();
        if let Some(existing) = bucket.iter_mut().find(|entry| entry.key == key) {
            self.bytes -= existing.bytes;
            existing.value = value;
            existing.bytes = bytes;
            *existing.used.get_mut() = stamp;
            self.bytes += bytes;
        } else {
            bucket.push(Entry {
                key,
                value,
                used: AtomicU64::new(stamp),
                bytes,
            });
            self.len += 1;
            self.bytes += bytes;
        }
        if self.len > self.max_entries || self.bytes > self.max_bytes {
            let target_entries = (self.max_entries * 3 / 4).max(1);
            let target_bytes = (self.max_bytes * 3 / 4).max(bytes).min(self.max_bytes);
            self.evict_to(target_entries, target_bytes, Some(stamp));
        }
    }

    pub(super) fn trim_to_budget(&mut self, max_bytes: usize) {
        if self.bytes > max_bytes {
            self.evict_to(self.max_entries, max_bytes, None);
        }
        self.buckets.shrink_to_fit();
    }

    fn evict_to(&mut self, target_entries: usize, target_bytes: usize, protect_stamp: Option<u64>) {
        if self.len <= target_entries && self.bytes <= target_bytes {
            return;
        }
        let mut order: Vec<(u64, u64, usize)> = Vec::with_capacity(self.len);
        for (&hash, bucket) in &mut self.buckets {
            for (index, entry) in bucket.iter_mut().enumerate() {
                order.push((*entry.used.get_mut(), hash, index));
            }
        }
        order.sort_unstable_by_key(|&(used, _, _)| used);

        let mut remaining_len = self.len;
        let mut remaining_bytes = self.bytes;
        let mut cutoff = None;
        for &(used, hash, index) in &order {
            if remaining_len <= target_entries && remaining_bytes <= target_bytes {
                break;
            }
            if protect_stamp == Some(used) {
                continue;
            }
            let entry_bytes = self.buckets[&hash][index].bytes;
            remaining_len -= 1;
            remaining_bytes -= entry_bytes;
            cutoff = Some(used);
        }

        let Some(cutoff) = cutoff else {
            return;
        };

        self.buckets.retain(|_, bucket| {
            bucket.retain(|entry| {
                let used = entry.used.load(Ordering::Relaxed);
                used > cutoff || protect_stamp == Some(used)
            });
            !bucket.is_empty()
        });
        self.len = self.buckets.values().map(Vec::len).sum();
        self.bytes = self
            .buckets
            .values()
            .flat_map(|bucket| bucket.iter())
            .map(|entry| entry.bytes)
            .sum();
    }

    pub(super) fn clear(&mut self) {
        self.buckets.clear();
        self.buckets.shrink_to_fit();
        self.len = 0;
        self.bytes = 0;
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }
}

struct SharedShaper {
    window: gpui::WindowTextSystem,
    shaped_hashes: HashSet<u64>,
    bytes: usize,
}

impl SharedShaper {
    fn new(text_system: Arc<gpui::TextSystem>) -> Self {
        Self {
            window: gpui::WindowTextSystem::new(text_system),
            shaped_hashes: HashSet::new(),
            bytes: WINDOW_TEXT_SYSTEM_OVERHEAD_BYTES,
        }
    }

    fn record(&mut self, hash: u64, shaped_bytes: usize, wrap_boundaries: usize) {
        if self.shaped_hashes.insert(hash) {
            self.bytes = self.bytes.saturating_add(shaped_bytes).saturating_add(64);
        } else {
            let wrap_bytes = WRAP_ENTRY_OVERHEAD_BYTES
                + wrap_boundaries * std::mem::size_of::<gpui::WrapBoundary>();
            self.bytes = self.bytes.saturating_add(wrap_bytes);
        }
    }
}

/// Two-generation wrapper around `gpui::WindowTextSystem`.
///
/// Rotating `current` into `previous` when a generation fills avoids a cold
/// miss cliff mid-resize while keeping memory strictly bounded.
struct TwoGenShaper {
    current: Option<SharedShaper>,
    previous: Option<SharedShaper>,
    max_bytes: usize,
}

impl TwoGenShaper {
    fn new(max_bytes: usize) -> Self {
        Self {
            current: None,
            previous: None,
            max_bytes,
        }
    }

    fn generation_limit(&self) -> usize {
        (self.max_bytes / 2).max(WINDOW_TEXT_SYSTEM_OVERHEAD_BYTES * 2)
    }

    fn bytes(&self) -> usize {
        self.current.as_ref().map_or(0, |s| s.bytes) + self.previous.as_ref().map_or(0, |s| s.bytes)
    }

    #[cfg(test)]
    fn shaper_count(&self) -> usize {
        usize::from(self.current.is_some()) + usize::from(self.previous.is_some())
    }

    fn drop_previous(&mut self) -> bool {
        self.previous.take().is_some()
    }

    fn clear(&mut self) {
        self.current = None;
        self.previous = None;
    }

    fn run<R>(
        &mut self,
        text_system: &Arc<gpui::TextSystem>,
        hash: u64,
        f: impl FnOnce(&gpui::WindowTextSystem) -> (R, usize, usize),
    ) -> R {
        let in_current = self
            .current
            .as_ref()
            .is_some_and(|shaper| shaper.shaped_hashes.contains(&hash));
        let in_previous = !in_current
            && self
                .previous
                .as_ref()
                .is_some_and(|shaper| shaper.shaped_hashes.contains(&hash));

        let result = if in_previous {
            let previous = self.previous.as_mut().expect("previous checked above");
            let (result, shaped_bytes, wrap_boundaries) = f(&previous.window);
            previous.record(hash, shaped_bytes, wrap_boundaries);
            result
        } else {
            let current = self
                .current
                .get_or_insert_with(|| SharedShaper::new(text_system.clone()));
            let (result, shaped_bytes, wrap_boundaries) = f(&current.window);
            current.record(hash, shaped_bytes, wrap_boundaries);
            result
        };

        let gen_limit = self.generation_limit();
        if self
            .current
            .as_ref()
            .is_some_and(|shaper| shaper.bytes >= gen_limit)
        {
            self.previous = self.current.take();
        }
        if self.bytes() > self.max_bytes {
            self.previous = None;
        }
        if self.bytes() > self.max_bytes {
            self.current = None;
        }
        result
    }
}

struct ClampedBucket {
    max_lines: usize,
    used: u64,
    shaper: TwoGenShaper,
}

/// Small bounded pool of shared `gpui::WindowTextSystem` instances.
///
/// Unclamped layouts share one two-generation text system so resizing wraps
/// previously shaped lines without re-invoking the platform shaper.
/// Line-clamped cuts are kept in separate buckets keyed by `max_lines` because
/// GPUI's `LineLayoutCache` does not include the line limit in its cache key.
pub(super) struct ShaperPool {
    text_system: Arc<gpui::TextSystem>,
    unclamped: TwoGenShaper,
    clamped: Vec<ClampedBucket>,
    clock: u64,
}

impl ShaperPool {
    pub(super) fn new(text_system: Arc<gpui::TextSystem>) -> Self {
        Self {
            text_system,
            unclamped: TwoGenShaper::new(MAX_UNCLAMPED_SHAPER_BYTES),
            clamped: Vec::new(),
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Runs `f` with the shared unclamped `WindowTextSystem`, then accounts the
    /// shaped bytes and rotates generations when crossing its byte budget.
    pub(super) fn with_unclamped<R>(
        &mut self,
        content_hash: u64,
        f: impl FnOnce(&gpui::WindowTextSystem) -> (R, usize, usize),
    ) -> R {
        self.unclamped.run(&self.text_system, content_hash, f)
    }

    /// Runs `f` with the shared `WindowTextSystem` for `max_lines`, evicting
    /// old buckets or generations when the clamped pool crosses its budget.
    pub(super) fn with_clamped<R>(
        &mut self,
        max_lines: usize,
        cut_hash: u64,
        f: impl FnOnce(&gpui::WindowTextSystem) -> (R, usize, usize),
    ) -> R {
        let stamp = self.tick();
        let index = if let Some(pos) = self.clamped.iter().position(|b| b.max_lines == max_lines) {
            self.clamped[pos].used = stamp;
            pos
        } else {
            if self.clamped.len() >= MAX_CLAMPED_SHAPERS {
                if let Some((oldest, _)) = self
                    .clamped
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, bucket)| bucket.used)
                {
                    self.clamped.swap_remove(oldest);
                }
            }
            self.clamped.push(ClampedBucket {
                max_lines,
                used: stamp,
                shaper: TwoGenShaper::new(MAX_CLAMPED_SHAPER_BYTES),
            });
            self.clamped.len() - 1
        };

        let result = self.clamped[index]
            .shaper
            .run(&self.text_system, cut_hash, f);

        while self.clamped_bytes() > MAX_CLAMPED_SHAPER_BYTES {
            let victim = self
                .clamped
                .iter()
                .enumerate()
                .filter(|(_, bucket)| bucket.max_lines != max_lines)
                .min_by_key(|(_, bucket)| bucket.used)
                .map(|(i, _)| i);
            if let Some(victim) = victim {
                if !self.clamped[victim].shaper.drop_previous() {
                    self.clamped.swap_remove(victim);
                }
            } else if let Some(pos) = self
                .clamped
                .iter()
                .position(|bucket| bucket.max_lines == max_lines)
            {
                if !self.clamped[pos].shaper.drop_previous() {
                    self.clamped.swap_remove(pos);
                }
            } else {
                break;
            }
        }
        result
    }

    fn clamped_bytes(&self) -> usize {
        self.clamped
            .iter()
            .map(|bucket| bucket.shaper.bytes())
            .sum()
    }

    pub(super) fn clear(&mut self) {
        self.unclamped.clear();
        self.clamped.clear();
        self.clamped.shrink_to_fit();
    }

    #[cfg(test)]
    pub(super) fn shaper_count(&self) -> usize {
        self.unclamped.shaper_count()
            + self
                .clamped
                .iter()
                .map(|bucket| bucket.shaper.shaper_count())
                .sum::<usize>()
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.unclamped.bytes() + self.clamped_bytes()
    }
}
