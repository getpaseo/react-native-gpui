//! What text shaping keeps between calls.
//!
//! A shaped paragraph is kept for the width it was asked for. A drag asks for a
//! new width on every pixel, so each paragraph also keeps the `LineShaper` that
//! made it: GPUI wraps the lines a shaper already holds to another width
//! without shaping them again.

use gpui::SharedString;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

const MAX_ENTRIES: usize = 12_288;
const MAX_BYTES: usize = 48 << 20;

struct Entry<V> {
    value: V,
    used: AtomicU64,
    bytes: usize,
}

/// A cache bounded by count and by approximate size. Past either bound the
/// least recently used quarter goes, so a screenful of text that was shaped off
/// the main thread is still there when it is painted. Reading needs only a
/// shared borrow, so readers behind a `RwLock` do not wait on each other.
pub(super) struct Lru<K, V> {
    entries: HashMap<K, Entry<V>>,
    bytes: usize,
    clock: AtomicU64,
}

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            clock: AtomicU64::new(0),
        }
    }
}

impl<K: Eq + Hash, V: Clone> Lru<K, V> {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) fn get(&self, key: &K) -> Option<V> {
        let entry = self.entries.get(key)?;
        entry.used.store(self.tick(), Ordering::Relaxed);
        Some(entry.value.clone())
    }

    pub(super) fn insert(&mut self, key: K, value: V, bytes: usize) {
        let used = AtomicU64::new(self.tick());
        let entry = Entry { value, used, bytes };
        if let Some(previous) = self.entries.insert(key, entry) {
            self.bytes -= previous.bytes;
        }
        self.bytes += bytes;
        if self.entries.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            self.evict();
        }
    }

    fn evict(&mut self) {
        let mut stamps: Vec<u64> = self
            .entries
            .values_mut()
            .map(|entry| *entry.used.get_mut())
            .collect();
        let cut = stamps.len() / 4;
        let (_, threshold, _) = stamps.select_nth_unstable(cut);
        let threshold = *threshold;
        self.entries
            .retain(|_, entry| *entry.used.get_mut() > threshold);
        self.bytes = self.entries.values().map(|entry| entry.bytes).sum();
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

/// How many layouts a shaper makes before it starts over. GPUI drops lines from
/// its cache when a window finishes a frame. No window owns a shaper's, so
/// every width it wraps to stays until the shaper is replaced.
const MAX_LAYOUTS: usize = 128;

/// The GPUI line caches of one paragraph.
pub(super) struct LineShaper {
    text_system: Arc<gpui::TextSystem>,
    lines: gpui::WindowTextSystem,
    /// The text last cut to fit, and its lines.
    cut: Option<(SharedString, gpui::WindowTextSystem)>,
    layouts: usize,
}

impl LineShaper {
    pub(super) fn new(text_system: Arc<gpui::TextSystem>) -> Self {
        Self {
            lines: gpui::WindowTextSystem::new(text_system.clone()),
            cut: None,
            layouts: 0,
            text_system,
        }
    }

    /// Call once for each layout of the paragraph.
    pub(super) fn start_layout(&mut self) {
        if self.layouts == MAX_LAYOUTS {
            *self = Self::new(self.text_system.clone());
        }
        self.layouts += 1;
    }

    /// Shapes the paragraph's own text. Never give it a line limit.
    pub(super) fn lines(&self) -> &gpui::WindowTextSystem {
        &self.lines
    }

    /// Shapes `cut`, text already cut to fit, under its line limit. GPUI does
    /// not tell cached lines apart by their limit, so these stay out of `lines`.
    /// Only the latest cut is kept: neighbouring widths cut the same way, and a
    /// long drag makes many cuts that are not seen again.
    pub(super) fn cut_lines(&mut self, cut: &SharedString) -> &gpui::WindowTextSystem {
        let text_system = &self.text_system;
        let fresh = || gpui::WindowTextSystem::new(text_system.clone());
        let (last, lines) = self.cut.get_or_insert_with(|| (cut.clone(), fresh()));
        if last != cut {
            *last = cut.clone();
            *lines = fresh();
        }
        lines
    }
}
