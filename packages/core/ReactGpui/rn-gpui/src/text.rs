//! Paragraph shaping shared by Fabric measurement and GPUI painting.
//!
//! Fabric asks for text measurements from its JS/layout thread. The GPUI
//! `TextSystem` is an `Arc`-shared, synchronized service, so this module shapes
//! there and keeps the paintable result in a bounded cache for the UI thread.

mod cache;
mod clamp;
mod flow;
mod line;
#[cfg(test)]
mod shaping_tests;

use cache::{Lru, ShaperPool};
use clamp::{clamp_wrapped_lines, total_rows};
use flow::{needs_flow, AttachmentBox, RunBox, Shaper};
use gpui::{
    canvas, font, point, prelude::*, px, App, ContentMask, Font, FontStyle, FontWeight,
    SharedString, StrikethroughStyle, TextAlign, TextRun, UnderlineStyle,
};
use line::{
    content_extent, font_extent, natural_line_height, wrapped_line_bytes, ParagraphLine,
    WrappedRows,
};
use rn_gpui_sys::ffi::{AttachmentFlat, LineFlat, MeasureResult, ParagraphFlat, TextFragmentFlat};
use std::{
    borrow::Cow,
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, PoisonError, RwLock, Weak,
    },
    time::Duration,
};

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct FragmentKey {
    text: String,
    font_family: String,
    font_size: u32,
    font_weight: u16,
    italic: bool,
    color: u32,
    line_height: u32,
    letter_spacing: u32,
    underline: bool,
    strikethrough: bool,
    text_transform: u8,
    font_variant: u32,
    background_color: u32,
    is_attachment: bool,
    attachment_width: u32,
    attachment_height: u32,
}

impl FragmentKey {
    fn matches(&self, fragment: &TextFragmentFlat) -> bool {
        self.text == fragment.text
            && self.font_family == fragment.font_family
            && self.font_size == fragment.font_size.to_bits()
            && self.font_weight == fragment.font_weight
            && self.italic == fragment.italic
            && self.color == fragment.color
            && self.line_height == fragment.line_height.to_bits()
            && self.letter_spacing == fragment.letter_spacing.to_bits()
            && self.underline == fragment.underline
            && self.strikethrough == fragment.strikethrough
            && self.text_transform == fragment.text_transform
            && self.font_variant == fragment.font_variant
            && self.background_color == fragment.background_color
            && self.is_attachment == fragment.is_attachment
            && self.attachment_width == fragment.attachment_width.to_bits()
            && self.attachment_height == fragment.attachment_height.to_bits()
    }

    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.text.capacity() + self.font_family.capacity()
    }
}

fn hash_fragment_flat(fragment: &TextFragmentFlat, state: &mut impl Hasher) {
    fragment.text.hash(state);
    fragment.font_family.hash(state);
    fragment.font_size.to_bits().hash(state);
    fragment.font_weight.hash(state);
    fragment.italic.hash(state);
    fragment.color.hash(state);
    fragment.line_height.to_bits().hash(state);
    fragment.letter_spacing.to_bits().hash(state);
    fragment.underline.hash(state);
    fragment.strikethrough.hash(state);
    fragment.text_transform.hash(state);
    fragment.font_variant.hash(state);
    fragment.background_color.hash(state);
    fragment.is_attachment.hash(state);
    fragment.attachment_width.to_bits().hash(state);
    fragment.attachment_height.to_bits().hash(state);
}

impl From<&TextFragmentFlat> for FragmentKey {
    fn from(fragment: &TextFragmentFlat) -> Self {
        Self {
            text: fragment.text.clone(),
            font_family: fragment.font_family.clone(),
            font_size: fragment.font_size.to_bits(),
            font_weight: fragment.font_weight,
            italic: fragment.italic,
            color: fragment.color,
            line_height: fragment.line_height.to_bits(),
            letter_spacing: fragment.letter_spacing.to_bits(),
            underline: fragment.underline,
            strikethrough: fragment.strikethrough,
            text_transform: fragment.text_transform,
            font_variant: fragment.font_variant,
            background_color: fragment.background_color,
            is_attachment: fragment.is_attachment,
            attachment_width: fragment.attachment_width.to_bits(),
            attachment_height: fragment.attachment_height.to_bits(),
        }
    }
}

/// What a paragraph's lines are shaped from, whatever the width.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct ContentKey {
    fragments: Vec<FragmentKey>,
    max_lines: i32,
}

impl ContentKey {
    fn from_flat(paragraph: &ParagraphFlat) -> Self {
        Self {
            fragments: paragraph.fragments.iter().map(FragmentKey::from).collect(),
            max_lines: paragraph.max_lines,
        }
    }

    fn matches(&self, paragraph: &ParagraphFlat) -> bool {
        self.max_lines == paragraph.max_lines
            && self.fragments.len() == paragraph.fragments.len()
            && self
                .fragments
                .iter()
                .zip(&paragraph.fragments)
                .all(|(key, fragment)| key.matches(fragment))
    }

    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .fragments
                .iter()
                .map(FragmentKey::approx_bytes)
                .sum::<usize>()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParagraphKey {
    content: Arc<ContentKey>,
    width: u32,
    text_align: u8,
    ellipsize: u8,
    fit: Option<u32>,
    scale: u32,
    empty_line: bool,
}

impl ParagraphKey {
    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.content.approx_bytes()
    }
}

/// Borrowed lookup key so cache hits never clone fragment strings or allocate.
struct ParagraphLookup<'a> {
    paragraph: &'a ParagraphFlat,
    content_hash: u64,
    unclamped_hash: u64,
    hash: u64,
    width: u32,
    text_align: u8,
    ellipsize: u8,
    fit: Option<u32>,
    scale: u32,
    empty_line: bool,
    font_generation: u64,
}

impl<'a> ParagraphLookup<'a> {
    fn new(paragraph: &'a ParagraphFlat, width: f32, generation: u64) -> Self {
        let width_bits = width.to_bits();
        let text_align = resolve_alignment(paragraph.text_align);
        let ellipsize = paragraph.ellipsize;
        let fit = paragraph
            .adjusts_to_fit
            .then_some(paragraph.min_font_scale.to_bits());
        let scale = device_scale().to_bits();
        let empty_line = paragraph.measure_empty_line;

        let mut unclamped_hasher = DefaultHasher::new();
        paragraph.fragments.len().hash(&mut unclamped_hasher);
        for fragment in &paragraph.fragments {
            hash_fragment_flat(fragment, &mut unclamped_hasher);
        }
        let unclamped_hash = unclamped_hasher.finish();

        let mut content_hasher = DefaultHasher::new();
        unclamped_hash.hash(&mut content_hasher);
        paragraph.max_lines.hash(&mut content_hasher);
        let content_hash = content_hasher.finish();

        let mut key_hasher = DefaultHasher::new();
        content_hash.hash(&mut key_hasher);
        width_bits.hash(&mut key_hasher);
        text_align.hash(&mut key_hasher);
        ellipsize.hash(&mut key_hasher);
        fit.hash(&mut key_hasher);
        scale.hash(&mut key_hasher);
        empty_line.hash(&mut key_hasher);

        Self {
            paragraph,
            content_hash,
            unclamped_hash,
            hash: key_hasher.finish(),
            width: width_bits,
            text_align,
            ellipsize,
            fit,
            scale,
            empty_line,
            font_generation: generation,
        }
    }

    fn matches(&self, key: &ParagraphKey) -> bool {
        key.width == self.width
            && key.text_align == self.text_align
            && key.ellipsize == self.ellipsize
            && key.fit == self.fit
            && key.scale == self.scale
            && key.empty_line == self.empty_line
            && key.content.matches(self.paragraph)
    }

    fn to_owned(&self, content: Arc<ContentKey>) -> ParagraphKey {
        ParagraphKey {
            content,
            width: self.width,
            text_align: self.text_align,
            ellipsize: self.ellipsize,
            fit: self.fit,
            scale: self.scale,
            empty_line: self.empty_line,
        }
    }
}

struct ShapedParagraph {
    lines: Vec<ParagraphLine>,
    attachments: Vec<AttachmentFlat>,
    width: f32,
    height: f32,
    visual_lines: usize,
    text_align: TextAlign,
    font_generation: u64,
}

impl ShapedParagraph {
    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .lines
                .iter()
                .map(ParagraphLine::approx_bytes)
                .sum::<usize>()
            + self.attachments.capacity() * std::mem::size_of::<AttachmentFlat>()
    }
}

#[derive(Default)]
struct ParagraphCache {
    entries: Lru<ParagraphKey, Arc<ShapedParagraph>>,
    /// Weak intern table so multiple cached widths of one paragraph share a
    /// single `Arc<ContentKey>` without cloning fragment strings.
    contents: HashMap<u64, Vec<Weak<ContentKey>>>,
}

impl ParagraphCache {
    fn get(&self, lookup: &ParagraphLookup<'_>) -> Option<Arc<ShapedParagraph>> {
        self.entries.get_by(lookup.hash, |key| lookup.matches(key))
    }

    fn insert(&mut self, lookup: &ParagraphLookup<'_>, shaped: Arc<ShapedParagraph>) {
        let content = self.intern_content(lookup.content_hash, lookup.paragraph);
        let key = lookup.to_owned(content);
        let bytes = key.approx_bytes() + shaped.approx_bytes();
        self.entries.insert(lookup.hash, key, shaped, bytes);
        if self.contents.len() > cache::MAX_PARAGRAPH_ENTRIES {
            self.prune_dead_contents();
        }
    }

    fn intern_content(&mut self, hash: u64, paragraph: &ParagraphFlat) -> Arc<ContentKey> {
        let bucket = self.contents.entry(hash).or_default();
        let mut found = None;
        bucket.retain(|weak| {
            let Some(strong) = weak.upgrade() else {
                return false;
            };
            if found.is_none() && strong.matches(paragraph) {
                found = Some(strong);
            }
            true
        });
        if let Some(existing) = found {
            return existing;
        }
        let created = Arc::new(ContentKey::from_flat(paragraph));
        bucket.push(Arc::downgrade(&created));
        created
    }

    fn prune_dead_contents(&mut self) {
        self.contents.retain(|_, bucket| {
            bucket.retain(|weak| weak.strong_count() > 0);
            !bucket.is_empty()
        });
        self.contents.shrink_to_fit();
    }

    fn trim_to_budget(&mut self, max_bytes: usize) {
        self.entries.trim_to_budget(max_bytes);
        self.prune_dead_contents();
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.contents.clear();
        self.contents.shrink_to_fit();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.entries.bytes()
    }
}

/// Target paragraph cache byte budget after idle trimming or bulk unmount.
const IDLE_TRIM_BUDGET_BYTES: usize = 4 << 20;
/// Idle duration without text shaping activity before trimming `TextService`.
const IDLE_TRIM_DELAY: Duration = Duration::from_secs(15);
/// Interval used by the app-owned idle watcher to observe quiet periods while
/// caches hold trimmable state.
const IDLE_TRIM_CHECK_INTERVAL: Duration = Duration::from_secs(5);

struct TextIdleTrimTask(#[allow(dead_code)] gpui::Task<()>);
impl gpui::Global for TextIdleTrimTask {}

struct TextService {
    text_system: Arc<gpui::TextSystem>,
    /// Shaped paragraphs, by content and layout width.
    paragraphs: RwLock<ParagraphCache>,
    /// Small shared pool of GPUI `WindowTextSystem`s for fast re-wrapping.
    shapers: Mutex<ShaperPool>,
    /// Cached installed display family names, invalidated when fonts are added.
    installed_fonts: RwLock<Option<Arc<InstalledFonts>>>,
    /// Incremented whenever this service forgets shaped text or fonts change.
    font_generation: AtomicU64,
    activity_generation: AtomicU64,
    has_idle_work: AtomicBool,
}

/// The box a text was measured into is rounded to the pixel grid, so it can be
/// a hair narrower than the text it was measured for. Text that fits within that
/// hair is not truncated, and keeps its line.
const ROUNDING_SLACK: f32 = 0.5;

/// A paragraph shaped off the main thread, kept with the node that paints it.
/// `width` is the content width it was shaped for.
#[derive(Clone)]
pub struct PreparedParagraph {
    shaped: Arc<ShapedParagraph>,
    width: f32,
    font_generation: u64,
}

impl PreparedParagraph {
    pub(crate) fn fits(&self, width: f32) -> bool {
        let current_generation = TEXT_SERVICE.get().map(|service| service.font_generation());
        current_generation == Some(self.font_generation) && (self.width - width).abs() <= 0.05
    }
}

/// Takes the paragraph a handle from `rn_gpui_prepare_text` stands for.
pub(crate) fn take_prepared(handle: u64, width: f32) -> Option<PreparedParagraph> {
    rn_gpui_sys::take_prepared(handle)
        .and_then(|any| any.downcast::<ShapedParagraph>().ok())
        .map(|shaped| {
            let font_generation = shaped.font_generation;
            PreparedParagraph {
                shaped,
                width,
                font_generation,
            }
        })
}

static TEXT_SERVICE: OnceLock<Arc<TextService>> = OnceLock::new();
static DEVICE_SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000);

/// The pixel density line metrics are rounded at. A browser lays text out in
/// device pixels, so a line is a whole number of them.
pub(crate) fn set_device_scale(scale: f32) {
    if scale.is_finite() && scale > 0.0 {
        DEVICE_SCALE.store(scale.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
}

fn device_scale() -> f32 {
    f32::from_bits(DEVICE_SCALE.load(std::sync::atomic::Ordering::Relaxed))
}
static FONT_ALIASES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
static FONT_DATA: OnceLock<RwLock<HashMap<String, Arc<Vec<u8>>>>> = OnceLock::new();

fn font_aliases() -> &'static RwLock<HashMap<String, String>> {
    FONT_ALIASES.get_or_init(|| RwLock::new(HashMap::new()))
}

fn font_data() -> &'static RwLock<HashMap<String, Arc<Vec<u8>>>> {
    FONT_DATA.get_or_init(|| RwLock::new(HashMap::new()))
}

/// A font family as a lookup key. React Native for Windows names a font file's
/// family `/Assets/File.ttf#Family`, and icon libraries ask for it that way once
/// `Platform.OS` is `windows`: the family after the `#` is the name the font
/// is registered under.
fn normalized_font_name(name: &str) -> String {
    let name = name.rsplit_once('#').map_or(name, |(_, family)| family);
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn remember_font(alias: &str, path: Option<&Path>, bytes: &[u8]) {
    let mut keys = vec![normalized_font_name(alias)];
    if let Some(stem) = path
        .and_then(Path::file_stem)
        .and_then(|stem| stem.to_str())
    {
        let stem = normalized_font_name(stem);
        keys.push(stem.clone());
        for suffix in [
            "regular",
            "semibold",
            "bold",
            "extrabold",
            "light",
            "medium",
        ] {
            if let Some(base) = stem.strip_suffix(suffix) {
                keys.push(base.to_owned());
            }
        }
    }
    let bytes = Arc::new(bytes.to_vec());
    let mut fonts = font_data()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for key in keys.into_iter().filter(|key| !key.is_empty()) {
        fonts.insert(key, bytes.clone());
    }
}

fn supported_font_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension.to_ascii_lowercase().as_str(), "ttf" | "otf"))
}

fn collect_font_files(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_font_files(&path, files);
        } else if supported_font_file(&path) {
            files.push(path);
        }
    }
}

enum FontLoaderState {
    Pending(Vec<(String, Vec<u8>)>),
    Ready(Arc<gpui::TextSystem>),
}

static FONT_LOADER_STATE: OnceLock<Mutex<FontLoaderState>> = OnceLock::new();

fn font_loader_state() -> &'static Mutex<FontLoaderState> {
    FONT_LOADER_STATE.get_or_init(|| Mutex::new(FontLoaderState::Pending(Vec::new())))
}

fn load_or_queue_custom_font(state: &Mutex<FontLoaderState>, alias: &str, bytes: &[u8]) -> bool {
    if alias.trim().is_empty() || bytes.is_empty() {
        return false;
    }
    let ready = {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *guard {
            FontLoaderState::Pending(queue) => {
                remember_font(alias, None, bytes);
                queue.push((alias.to_owned(), bytes.to_vec()));
                return true;
            }
            FontLoaderState::Ready(text_system) => text_system.clone(),
        }
    };
    install_custom_font(&ready, alias, bytes)
}

fn attach_font_text_system(state: &Mutex<FontLoaderState>, text_system: Arc<gpui::TextSystem>) {
    let queued = {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = std::mem::replace(&mut *guard, FontLoaderState::Ready(text_system.clone()));
        match previous {
            FontLoaderState::Pending(queue) => queue,
            FontLoaderState::Ready(_) => Vec::new(),
        }
    };
    for (alias, bytes) in queued {
        let _ = install_custom_font(&text_system, &alias, &bytes);
    }
}

/// Installs font-load and text-image handlers before the GPUI `App` exists.
/// Runtime font loads arriving during early JS eval are queued and registered
/// with `TextSystem` as soon as [`install_fonts`] runs.
pub(crate) fn install_early_fonts() {
    let _ = rn_gpui_sys::FONT_LOAD_HANDLER.set(Box::new(move |family, uri| {
        let Some(bytes) = load_font_source(uri) else {
            return false;
        };
        load_or_queue_custom_font(font_loader_state(), family, &bytes)
    }));
    let _ = rn_gpui_sys::TEXT_IMAGE_HANDLER.set(Box::new(render_text_image));
}

pub(crate) fn install_fonts(cx: &mut App) {
    install_early_fonts();
    let directory = crate::resources::default_assets_dir().map(|assets| assets.join("fonts"));
    if let Some(directory) = directory {
        let mut files = Vec::new();
        collect_font_files(&directory, &mut files);
        files.sort();
        if files.is_empty() {
            log::debug!("no desktop font assets found at {}", directory.display());
        } else {
            let fonts = files
                .iter()
                .filter_map(|path| {
                    let bytes = std::fs::read(path).ok()?;
                    let alias = path.file_stem()?.to_str()?;
                    remember_font(alias, Some(path), &bytes);
                    Some(Cow::Owned(bytes))
                })
                .collect();
            match cx.text_system().add_fonts(fonts) {
                Ok(()) => {
                    if let Some(service) = TEXT_SERVICE.get() {
                        service.invalidate_fonts();
                    }
                    log::info!("registered {} bundled desktop font(s)", files.len());
                }
                Err(error) => log::warn!("failed to register desktop font assets: {error:#}"),
            }
        }
    }
    attach_font_text_system(font_loader_state(), cx.text_system().clone());
}

fn load_font_source(uri: &str) -> Option<Vec<u8>> {
    if uri.starts_with("https://") || uri.starts_with("http://") {
        use futures::io::AsyncReadExt;
        use http_client::HttpClient;

        let client = crate::http_client::RnHttpClient::new();
        let mut response =
            futures::executor::block_on(client.get(uri, http_client::AsyncBody::empty(), true))
                .map_err(|error| log::warn!("failed to fetch font URI {uri}: {error:#}"))
                .ok()?;
        if !response.status().is_success() {
            log::warn!("font URI {uri} returned HTTP {}", response.status());
            return None;
        }
        let mut bytes = Vec::new();
        futures::executor::block_on(response.body_mut().read_to_end(&mut bytes))
            .map_err(|error| log::warn!("failed to read font URI {uri}: {error}"))
            .ok()?;
        return Some(bytes);
    }

    let path = crate::image_loader::file_uri_path(uri).unwrap_or_else(|| PathBuf::from(uri));
    match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            log::warn!("failed to read font file {}: {error}", path.display());
            None
        }
    }
}

fn install_custom_font(text_system: &gpui::TextSystem, alias: &str, bytes: &[u8]) -> bool {
    if alias.trim().is_empty() || bytes.is_empty() {
        return false;
    }
    let before = text_system.all_font_names();
    if let Err(error) = text_system.add_fonts(vec![Cow::Owned(bytes.to_vec())]) {
        log::warn!("could not add runtime font {alias}: {error:#}");
        return false;
    }
    let names = text_system.all_font_names();
    let family = names
        .iter()
        .find(|name| name.eq_ignore_ascii_case(alias))
        .or_else(|| {
            names.iter().find(|name| {
                !before.iter().any(|previous| previous == *name)
                    && name
                        .to_ascii_lowercase()
                        .contains(&alias.to_ascii_lowercase())
            })
        })
        .cloned()
        .unwrap_or_else(|| alias.to_owned());
    font_aliases()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(alias.to_owned(), family);
    remember_font(alias, None, bytes);
    log::info!("registered runtime font {alias}");
    if let Some(service) = TEXT_SERVICE.get() {
        service.invalidate_fonts();
    }
    true
}

fn render_text_image(family: &str, text: &str, font_size: f64, color: u32) -> String {
    use base64::Engine;
    use image::ImageEncoder;

    if !font_size.is_finite() || font_size <= 0.0 || font_size > 512.0 {
        return String::new();
    }
    let key = normalized_font_name(family);
    let bytes = font_data()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned();
    let Some(bytes) = bytes else {
        log::warn!("icon font {family} is not loaded");
        return String::new();
    };
    let Ok(font) = fontdue::Font::from_bytes(bytes.as_slice(), fontdue::FontSettings::default())
    else {
        log::warn!("could not parse icon font {family}");
        return String::new();
    };
    let Some(glyph) = text.chars().next() else {
        return String::new();
    };
    let (metrics, coverage) = font.rasterize(glyph, font_size as f32);
    if metrics.width == 0 || metrics.height == 0 {
        return String::new();
    }
    let red = (color >> 16) as u8;
    let green = (color >> 8) as u8;
    let blue = color as u8;
    let opacity = (color >> 24) as u8;
    // Keep the complete glyph bitmap inside the source image with a small
    // transparent edge. Some icon fonts have glyphs wider than their em size;
    // returning the tight bitmap makes Image's default fill crop their sides.
    let requested_size = (font_size.ceil() as usize).max(1);
    let width = requested_size.max(metrics.width.saturating_add(4));
    let height = requested_size.max(metrics.height);
    let left = (width - metrics.width) / 2;
    let top = (height - metrics.height) / 2;
    let mut rgba = vec![0; width * height * 4];
    for (index, alpha) in coverage.into_iter().enumerate() {
        let source_x = index % metrics.width;
        let source_y = index / metrics.width;
        let target = ((top + source_y) * width + left + source_x) * 4;
        rgba[target..target + 4].copy_from_slice(&[
            red,
            green,
            blue,
            ((u16::from(alpha) * u16::from(opacity) + 127) / 255) as u8,
        ]);
    }
    let mut png = std::io::Cursor::new(Vec::new());
    if image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            &rgba,
            width as u32,
            height as u32,
            image::ExtendedColorType::Rgba8,
        )
        .is_err()
    {
        return String::new();
    }
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png.into_inner())
    )
}

/// What the generic `monospace` family (React Native Android's name for it)
/// resolves to.
#[cfg(target_os = "macos")]
const MONOSPACE_FAMILY: &str = "Menlo";
#[cfg(target_os = "windows")]
const MONOSPACE_FAMILY: &str = "Consolas";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MONOSPACE_FAMILY: &str = "DejaVu Sans Mono";

/// What the generic `serif` family resolves to.
#[cfg(target_os = "macos")]
const SERIF_FAMILY: &str = "Georgia";
#[cfg(target_os = "windows")]
const SERIF_FAMILY: &str = "Times New Roman";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const SERIF_FAMILY: &str = "DejaVu Serif";

const SYSTEM_UI_FONT: &str = ".SystemUIFont";

static DEFAULT_FONT_FAMILY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn default_font_family_lock() -> &'static RwLock<Option<String>> {
    DEFAULT_FONT_FAMILY.get_or_init(|| RwLock::new(None))
}

fn normalize_default_font_family(family: &str) -> Option<String> {
    let trimmed = family.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

struct InstalledFonts {
    names: Vec<String>,
    by_lower: HashMap<String, String>,
}

impl InstalledFonts {
    fn from_names(names: Vec<String>) -> Self {
        let mut by_lower = HashMap::with_capacity(names.len());
        for name in &names {
            by_lower
                .entry(name.to_lowercase())
                .or_insert_with(|| name.clone());
        }
        Self { names, by_lower }
    }

    fn find(&self, candidate: &str) -> Option<&str> {
        self.by_lower
            .get(&candidate.to_lowercase())
            .map(String::as_str)
    }
}

/// Returns the cached display family names of all installed and runtime-loaded fonts.
pub fn all_font_names() -> Vec<String> {
    TEXT_SERVICE
        .get()
        .map(|service| service.installed_fonts().names.clone())
        .unwrap_or_default()
}

/// Returns the configured renderer-level default UI font stack, or `None` when unset.
pub fn default_font_family() -> Option<String> {
    default_font_family_lock()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Sets the renderer-level default UI font stack used for text that omits `fontFamily`.
/// Passing an empty or whitespace-only string restores `".SystemUIFont"`.
/// Idempotent: no cache flush or window refresh occurs when the normalized value is unchanged.
pub fn set_default_font_family(family: &str) {
    let next = normalize_default_font_family(family);
    let changed = {
        let mut slot = default_font_family_lock()
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if *slot == next {
            false
        } else {
            *slot = next;
            true
        }
    };
    if changed {
        if let Some(service) = TEXT_SERVICE.get() {
            service.forget();
        }
        crate::desktop::post_to_main(Box::new(|cx| {
            cx.refresh_windows();
        }));
    }
}

fn strip_matching_quotes(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"'))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn virtual_system_font(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        ".systemuifont" => Some(".SystemUIFont"),
        ".applesystemuifont" => Some(".AppleSystemUIFont"),
        ".applesystemuifontmonospaced" => Some(".AppleSystemUIFontMonospaced"),
        ".zedmono" => Some(".ZedMono"),
        ".zedsans" => Some(".ZedSans"),
        _ => None,
    }
}

fn split_css_font_list(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    for (idx, byte) in input.bytes().enumerate() {
        match (quote, byte) {
            (None, b'\'' | b'"') => quote = Some(byte),
            (Some(q), b) if b == q => quote = None,
            (None, b',') => {
                out.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

fn push_unique_family(families: &mut Vec<String>, family: String) {
    if !families
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&family))
    {
        families.push(family);
    }
}

fn resolve_css_candidates(
    css_list: &str,
    installed: &InstalledFonts,
    aliases: &HashMap<String, String>,
) -> (Vec<String>, bool, bool) {
    let mut families: Vec<String> = Vec::new();
    let mut saw_monospace = false;
    let mut saw_serif = false;

    let list = aliases
        .get(css_list)
        .map(String::as_str)
        .unwrap_or(css_list);

    for raw in split_css_font_list(list) {
        let trimmed = raw.trim();
        let unquoted = strip_matching_quotes(trimmed).trim();
        if unquoted.is_empty() {
            continue;
        }
        let aliased = aliases.get(unquoted).map(String::as_str);
        let candidate = aliased.unwrap_or(unquoted);
        let matched = match candidate.to_ascii_lowercase().as_str() {
            "normal" | "system-ui" | "-apple-system" | "blinkmacsystemfont" | "sans-serif" => {
                Some(SYSTEM_UI_FONT.to_owned())
            }
            "monospace" | "ui-monospace" => {
                saw_monospace = true;
                installed.find(MONOSPACE_FAMILY).map(str::to_owned)
            }
            "serif" => {
                saw_serif = true;
                installed.find(SERIF_FAMILY).map(str::to_owned)
            }
            _ => virtual_system_font(candidate)
                .map(str::to_owned)
                .or_else(|| installed.find(candidate).map(str::to_owned))
                .or_else(|| aliased.map(str::to_owned)),
        };
        if let Some(family) = matched {
            push_unique_family(&mut families, family);
        }
    }

    (families, saw_monospace, saw_serif)
}

fn resolve_font_with(
    css_list: &str,
    default_fallback: &str,
    installed: &InstalledFonts,
    aliases: &HashMap<String, String>,
) -> Font {
    let effective_input = if css_list.trim().is_empty() {
        default_fallback
    } else {
        css_list
    };
    let (mut families, saw_monospace, saw_serif) =
        resolve_css_candidates(effective_input, installed, aliases);

    if families.is_empty() {
        if saw_monospace {
            families.push(MONOSPACE_FAMILY.to_owned());
        } else if saw_serif {
            families.push(SERIF_FAMILY.to_owned());
        } else if effective_input != default_fallback && !default_fallback.trim().is_empty() {
            let (fallback_families, fallback_mono, fallback_serif) =
                resolve_css_candidates(default_fallback, installed, aliases);
            families = fallback_families;
            if families.is_empty() {
                if fallback_mono
                    || default_fallback
                        .trim()
                        .eq_ignore_ascii_case(MONOSPACE_FAMILY)
                {
                    families.push(MONOSPACE_FAMILY.to_owned());
                } else if fallback_serif
                    || default_fallback.trim().eq_ignore_ascii_case(SERIF_FAMILY)
                {
                    families.push(SERIF_FAMILY.to_owned());
                }
            }
        }
    }

    let mut iter = families.into_iter();
    let primary = iter.next().unwrap_or_else(|| SYSTEM_UI_FONT.to_owned());
    let mut resolved = font(primary);
    let fallbacks: Vec<String> = iter.collect();
    if !fallbacks.is_empty() {
        resolved.fallbacks = Some(gpui::FontFallbacks::from_fonts(fallbacks));
    }
    resolved
}

/// Resolves a CSS font list against cached installed fonts and generic aliases.
///
/// The first matched installed family becomes `Font::family`, and remaining
/// matched families (deduplicated) are attached as `Font::fallbacks`.
/// When `css_list` is empty or contains no installed matches, falls back to
/// the generic monospace/serif family if requested, otherwise `default_fallback`
/// (or the platform system UI font).
pub fn resolve_font(css_list: &str, default_fallback: &str) -> Font {
    let empty_installed;
    let cached_installed = TEXT_SERVICE.get().map(|service| service.installed_fonts());
    let installed = match cached_installed.as_deref() {
        Some(fonts) => fonts,
        None => {
            empty_installed = InstalledFonts::from_names(Vec::new());
            &empty_installed
        }
    };
    let aliases = font_aliases()
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    resolve_font_with(css_list, default_fallback, installed, &aliases)
}

fn font_size_of(size: f32) -> f32 {
    if size.is_finite() && size > 0.0 {
        size
    } else {
        14.0
    }
}

/// The OpenType features `fontVariant` asks for.
fn variant_features(variant: u32) -> Vec<(String, u32)> {
    const TAGS: [(u32, &str); 5] = [
        (1 << 1, "smcp"),
        (1 << 2, "onum"),
        (1 << 3, "lnum"),
        (1 << 4, "tnum"),
        (1 << 5, "pnum"),
    ];
    let mut features: Vec<(String, u32)> = TAGS
        .iter()
        .filter(|(bit, _)| variant & bit != 0)
        .map(|(_, tag)| ((*tag).to_owned(), 1))
        .collect();
    // `stylistic-one` to `stylistic-twenty` are `ss01` to `ss20`.
    for set in 1..=20u32 {
        if variant & (1 << (5 + set)) != 0 {
            features.push((format!("ss{set:02}"), 1));
        }
    }
    features
}

/// The fragment's text with its `textTransform` applied.
pub(crate) fn fragment_text(fragment: &TextFragmentFlat) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if fragment.is_attachment {
        return Cow::Borrowed("\u{FFFC}");
    }
    match fragment.text_transform {
        1 => Cow::Owned(fragment.text.to_uppercase()),
        2 => Cow::Owned(fragment.text.to_lowercase()),
        3 => {
            let mut out = String::with_capacity(fragment.text.len());
            let mut word_start = true;
            for ch in fragment.text.chars() {
                if word_start && ch.is_alphabetic() {
                    out.extend(ch.to_uppercase());
                } else {
                    out.push(ch);
                }
                word_start = ch.is_whitespace();
            }
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(fragment.text.as_str()),
    }
}

fn font_of(fragment: &TextFragmentFlat) -> Font {
    let mut font = if fragment.font_family.trim().is_empty() {
        let configured = default_font_family();
        resolve_font(configured.as_deref().unwrap_or(""), SYSTEM_UI_FONT)
    } else {
        resolve_font(&fragment.font_family, SYSTEM_UI_FONT)
    };
    font.weight = FontWeight(f32::from(fragment.font_weight));
    if fragment.italic {
        font.style = FontStyle::Italic;
    }
    if fragment.font_variant != 0 {
        font.features =
            gpui::FontFeatures(std::sync::Arc::new(variant_features(fragment.font_variant)));
    }
    font
}

/// One visual row of a shaped text: a hard line, or a wrapped piece of one.
/// `start..end` are byte offsets into the whole text. A wrapped row ends where
/// the next begins; a hard line's last row (`ends_line`) ends before its newline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TextRow {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) top: f32,
    pub(crate) height: f32,
    pub(crate) ends_line: bool,
    line: usize,
    row_in_line: usize,
    /// The byte offset in the whole text where this row's hard line starts.
    line_start: usize,
}

/// A caret place: a byte offset, plus which side of a soft wrap it sits on.
/// An offset where one row wraps into the next is the end of the first and the
/// start of the second; `upstream` picks the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CaretPlace {
    pub(crate) offset: usize,
    pub(crate) upstream: bool,
}

/// The rows of a shaped text and where every byte offset sits in them. Hit
/// testing, the caret, selection rectangles, vertical movement and the scroll
/// extent of a text input all read this, so they cannot disagree about where a
/// wrapped line breaks.
pub(crate) struct TextGeometry {
    shaped: Arc<ShapedParagraph>,
    rows: Vec<TextRow>,
}

impl TextGeometry {
    /// Shapes `paragraph` into `width`; a width of zero or less does not wrap.
    /// Text with no lines still has one empty row, `empty_row_height` tall.
    pub(crate) fn shape(
        paragraph: &ParagraphFlat,
        width: f32,
        empty_row_height: f32,
    ) -> Option<Self> {
        let shaped = TEXT_SERVICE.get()?.shape(paragraph, width);
        let mut rows = Vec::with_capacity(shaped.visual_lines.max(1));
        let mut line_start = 0usize;
        let mut top = 0.0f32;
        for (line_index, line) in shaped.lines.iter().enumerate() {
            let spans = line.row_spans();
            let last = spans.len().saturating_sub(1);
            for (row_in_line, span) in spans.into_iter().enumerate() {
                rows.push(TextRow {
                    start: line_start + span.range.start,
                    end: line_start + span.range.end,
                    top: top + span.top,
                    height: span.height,
                    ends_line: row_in_line == last,
                    line: line_index,
                    row_in_line,
                    line_start,
                });
            }
            top += line.height();
            line_start += line.len() + 1;
        }
        if rows.is_empty() {
            rows.push(TextRow {
                start: 0,
                end: 0,
                top: 0.0,
                height: empty_row_height,
                ends_line: true,
                line: 0,
                row_in_line: 0,
                line_start: 0,
            });
        }
        Some(Self { shaped, rows })
    }

    pub(crate) fn rows(&self) -> &[TextRow] {
        &self.rows
    }

    /// The bottom of the last row.
    pub(crate) fn height(&self) -> f32 {
        self.rows.last().map_or(0.0, |row| row.top + row.height)
    }

    /// The row holding `place`.
    pub(crate) fn row_of(&self, place: CaretPlace) -> usize {
        let mut found = 0;
        for (index, row) in self.rows.iter().enumerate() {
            if place.offset >= row.start && place.offset <= row.end {
                found = index;
                if place.upstream {
                    break;
                }
            }
        }
        found
    }

    /// The row a vertical position falls in; above the first is the first, below
    /// the last is the last.
    pub(crate) fn row_at_y(&self, y: f32) -> usize {
        self.rows
            .iter()
            .rposition(|row| row.top <= y)
            .unwrap_or_default()
    }

    /// How far right of its row's left edge `offset` sits.
    pub(crate) fn x_in_row(&self, row: usize, offset: usize) -> f32 {
        let row = self.rows[row];
        let Some(line) = self.shaped.lines.get(row.line) else {
            return 0.0;
        };
        line.x_in_row(
            row.row_in_line,
            offset.clamp(row.start, row.end) - row.line_start,
        )
    }

    /// The place in `row` closest to `x`, measured from the row's left edge.
    pub(crate) fn place_at_x(&self, row: usize, x: f32) -> CaretPlace {
        let row = self.rows[row];
        let Some(line) = self.shaped.lines.get(row.line) else {
            return CaretPlace::default();
        };
        let local = line.closest_in_row(row.row_in_line, x);
        let offset = (row.line_start + local).clamp(row.start, row.end);
        CaretPlace {
            offset,
            upstream: !row.ends_line && offset == row.end,
        }
    }
}

/// The paragraph's text, the run for each non-empty fragment, what each asks
/// for besides its font, and the number of inline attachment fragments.
fn make_runs(paragraph: &ParagraphFlat) -> (String, Vec<TextRun>, Vec<RunBox>, usize) {
    let mut text = String::new();
    let mut runs = Vec::with_capacity(paragraph.fragments.len());
    let mut boxes = Vec::with_capacity(paragraph.fragments.len());
    let mut attachment_count = 0usize;
    for fragment in &paragraph.fragments {
        if !fragment.is_attachment && fragment.text.is_empty() {
            continue;
        }
        let color = crate::style::color(if fragment.color == 0 {
            0xFF00_0000
        } else {
            fragment.color
        });
        let shown = fragment_text(fragment);
        let attachment = fragment.is_attachment.then(|| {
            let index = attachment_count;
            attachment_count += 1;
            AttachmentBox {
                index,
                width: if fragment.attachment_width.is_finite() && fragment.attachment_width > 0.0 {
                    fragment.attachment_width
                } else {
                    0.0
                },
                height: if fragment.attachment_height.is_finite()
                    && fragment.attachment_height > 0.0
                {
                    fragment.attachment_height
                } else {
                    0.0
                },
            }
        });
        runs.push(TextRun {
            len: shown.len(),
            font: font_of(fragment),
            color,
            background_color: (!fragment.is_attachment && fragment.background_color >> 24 != 0)
                .then(|| crate::style::color(fragment.background_color)),
            underline: (!fragment.is_attachment && fragment.underline).then_some(UnderlineStyle {
                thickness: px(1.0),
                color: None,
                wavy: false,
            }),
            strikethrough: (!fragment.is_attachment && fragment.strikethrough).then_some(
                StrikethroughStyle {
                    thickness: px(1.0),
                    color: None,
                },
            ),
        });
        boxes.push(RunBox {
            size: font_size_of(fragment.font_size),
            line_height: fragment.line_height,
            attachment,
        });
        text.push_str(&shown);
    }
    (text, runs, boxes, attachment_count)
}

/// `natural` and `start` follow the trailing edge's mirror in a right-to-left
/// layout, `end` the leading one; `left` and `right` stay literal.
fn resolve_alignment(value: u8) -> u8 {
    if !crate::builtins::i18n::rtl_active() {
        return value;
    }
    match value {
        0 | 5 => 3,
        6 => 1,
        other => other,
    }
}

fn text_align(value: u8) -> TextAlign {
    match value {
        2 => TextAlign::Center,
        3 | 6 => TextAlign::Right,
        _ => TextAlign::Left,
    }
}

/// `paragraph` with every font size and line height multiplied by `scale`.
fn scaled(paragraph: &ParagraphFlat, scale: f32) -> ParagraphFlat {
    let mut next = paragraph.clone();
    for fragment in &mut next.fragments {
        fragment.font_size = font_size_of(fragment.font_size) * scale;
        fragment.line_height *= scale;
    }
    next
}

/// The paragraph's fallback font and size for empty lines or empty paragraphs.
fn base_font_and_size(paragraph: &ParagraphFlat) -> (Font, f32) {
    let base_fragment = paragraph
        .fragments
        .iter()
        .find(|fragment| !fragment.text.is_empty())
        .or_else(|| paragraph.fragments.first());
    let font_size = base_fragment
        .map(|fragment| font_size_of(fragment.font_size))
        .unwrap_or(14.0);
    let base_font = base_fragment.map(font_of).unwrap_or_default();
    (base_font, font_size)
}

/// Counts merged decoration runs GPUI produces for `runs`.
fn count_decoration_runs(runs: &[TextRun]) -> usize {
    let mut count = 0usize;
    let mut prev: Option<&TextRun> = None;
    for run in runs.iter().filter(|run| run.len > 0) {
        let same = prev.is_some_and(|last| {
            last.color == run.color
                && last.underline == run.underline
                && last.strikethrough == run.strikethrough
                && last.background_color == run.background_color
        });
        if !same {
            count += 1;
            prev = Some(run);
        }
    }
    count.max(1)
}

fn hash_cut(text: &str, font_size: f32, runs: &[TextRun]) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    font_size.to_bits().hash(&mut hasher);
    runs.len().hash(&mut hasher);
    for run in runs {
        run.len.hash(&mut hasher);
        run.font.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
static TRIM_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static LAST_TRIM_POST_BYTES: AtomicU64 = AtomicU64::new(0);

/// Trims cached shaped paragraphs and releases retained GPUI shaper arenas.
pub(crate) fn trim_caches() {
    if let Some(service) = TEXT_SERVICE.get() {
        service.trim_to_budget(IDLE_TRIM_BUDGET_BYTES);
        #[cfg(test)]
        TRIM_CALLS.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
pub(crate) fn test_total_cached_bytes() -> usize {
    TEXT_SERVICE
        .get()
        .map_or(0, |service| service.total_cached_bytes())
}

#[cfg(test)]
pub(crate) fn test_trim_stats() -> (u64, usize) {
    (
        TRIM_CALLS.load(Ordering::Acquire),
        LAST_TRIM_POST_BYTES.load(Ordering::Acquire) as usize,
    )
}

#[cfg(test)]
pub(crate) fn test_shape_for_store(paragraph: &ParagraphFlat, width: f32) {
    if let Some(service) = TEXT_SERVICE.get() {
        let _ = service.shape(paragraph, width);
    }
}

/// Spawns an app-owned background task that trims `service` to
/// `IDLE_TRIM_BUDGET_BYTES` once `IDLE_TRIM_DELAY` elapses with no shaping
/// activity. Dropping the returned `Task` cancels the watcher cleanly.
fn spawn_idle_trim_task(
    service: Arc<TextService>,
    executor: gpui::BackgroundExecutor,
) -> gpui::Task<()> {
    let weak = Arc::downgrade(&service);
    let timer_executor = executor.clone();
    executor.spawn(async move {
        let mut last_seen = weak.upgrade().map_or(0, |service| {
            service.activity_generation.load(Ordering::Acquire)
        });
        let mut quiet = Duration::ZERO;
        loop {
            let sleep = {
                let Some(service) = weak.upgrade() else {
                    return;
                };
                if service.has_idle_work.load(Ordering::Acquire) {
                    IDLE_TRIM_CHECK_INTERVAL
                } else {
                    quiet = Duration::ZERO;
                    last_seen = service.activity_generation.load(Ordering::Acquire);
                    IDLE_TRIM_DELAY
                }
            };
            timer_executor.timer(sleep).await;
            let Some(service) = weak.upgrade() else {
                return;
            };
            if !service.has_idle_work.load(Ordering::Acquire) {
                quiet = Duration::ZERO;
                last_seen = service.activity_generation.load(Ordering::Acquire);
                continue;
            }
            let current = service.activity_generation.load(Ordering::Acquire);
            if current != last_seen {
                last_seen = current;
                quiet = Duration::ZERO;
                continue;
            }
            quiet = quiet.saturating_add(sleep);
            if quiet >= IDLE_TRIM_DELAY {
                service.trim_to_budget(IDLE_TRIM_BUDGET_BYTES);
                let _ =
                    crate::desktop::memory_pressure::maybe_relieve_malloc_on_idle(&timer_executor);
                quiet = Duration::ZERO;
                last_seen = service.activity_generation.load(Ordering::Acquire);
            }
        }
    })
}

impl TextService {
    fn new(text_system: Arc<gpui::TextSystem>) -> Self {
        let shapers = ShaperPool::new(text_system.clone());
        Self {
            text_system,
            paragraphs: RwLock::default(),
            shapers: Mutex::new(shapers),
            installed_fonts: RwLock::new(None),
            font_generation: AtomicU64::new(0),
            activity_generation: AtomicU64::new(0),
            has_idle_work: AtomicBool::new(false),
        }
    }

    fn font_generation(&self) -> u64 {
        self.font_generation.load(Ordering::Acquire)
    }

    fn note_activity(&self) {
        self.activity_generation.fetch_add(1, Ordering::Relaxed);
    }

    fn installed_fonts(&self) -> Arc<InstalledFonts> {
        if let Some(cached) = self
            .installed_fonts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return cached;
        }
        let built = Arc::new(InstalledFonts::from_names(
            self.text_system.all_font_names(),
        ));
        let mut guard = self
            .installed_fonts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        guard.get_or_insert(built).clone()
    }

    fn invalidate_fonts(&self) {
        *self
            .installed_fonts
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.forget();
    }

    /// Drops everything shaped, for when the fonts change.
    fn forget(&self) {
        self.font_generation.fetch_add(1, Ordering::Release);
        self.paragraphs
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.shapers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.has_idle_work.store(false, Ordering::Release);
    }

    /// Drops retained shaper arenas and trims the paragraph cache to `max_paragraph_bytes`.
    fn trim_to_budget(&self, max_paragraph_bytes: usize) {
        self.shapers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        {
            let mut paragraphs = self
                .paragraphs
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            paragraphs.trim_to_budget(max_paragraph_bytes);
            #[cfg(test)]
            LAST_TRIM_POST_BYTES.store(paragraphs.bytes() as u64, Ordering::Release);
        }
        if max_paragraph_bytes <= IDLE_TRIM_BUDGET_BYTES {
            self.has_idle_work.store(false, Ordering::Release);
        }
    }

    #[cfg(test)]
    fn paragraph_entries(&self) -> usize {
        self.paragraphs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    fn shaper_count(&self) -> usize {
        self.shapers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shaper_count()
    }

    #[cfg(test)]
    fn total_cached_bytes(&self) -> usize {
        let p = self
            .paragraphs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes();
        let s = self
            .shapers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes();
        p + s
    }

    fn keep(&self, lookup: &ParagraphLookup<'_>, shaped: Arc<ShapedParagraph>) {
        if lookup.font_generation != self.font_generation() {
            return;
        }
        self.paragraphs
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(lookup, shaped);
    }

    /// The largest scale, down to the paragraph's minimum, at which the text
    /// fits in `max_lines`; the paragraph at that scale, without the fit flag.
    fn fit_paragraph(&self, paragraph: &ParagraphFlat, width: f32) -> ParagraphFlat {
        let floor = if paragraph.min_font_scale > 0.0 {
            paragraph.min_font_scale.min(1.0)
        } else {
            0.1
        };
        let mut probe = paragraph.clone();
        probe.adjusts_to_fit = false;
        probe.max_lines = 0;
        let mut scale = 1.0f32;
        loop {
            let shaped = self.shape(&scaled(&probe, scale), width);
            if shaped.visual_lines <= paragraph.max_lines as usize || scale <= floor {
                break;
            }
            scale = (scale * 0.95).max(floor);
        }
        let mut fitted = scaled(paragraph, scale);
        fitted.adjusts_to_fit = false;
        fitted
    }

    fn shape(&self, paragraph: &ParagraphFlat, width: f32) -> Arc<ShapedParagraph> {
        self.note_activity();
        let width = if width.is_finite() && width > 0.0 {
            width
        } else {
            f32::MAX
        };
        let lookup = ParagraphLookup::new(paragraph, width, self.font_generation());
        if let Some(shaped) = self
            .paragraphs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&lookup)
        {
            return shaped;
        }
        self.has_idle_work.store(true, Ordering::Release);

        if paragraph.adjusts_to_fit && paragraph.max_lines > 0 && width < f32::MAX {
            let fitted = self.fit_paragraph(paragraph, width);
            let shaped = self.shape(&fitted, width);
            self.keep(&lookup, shaped.clone());
            return shaped;
        }

        let (text, runs, boxes, attachment_count) = make_runs(paragraph);
        let explicit_line_height = paragraph
            .fragments
            .iter()
            .map(|fragment| fragment.line_height)
            .find(|height| height.is_finite() && *height > 0.0);
        let (lines, fills_width) = {
            let mut pool = self.shapers.lock().unwrap_or_else(PoisonError::into_inner);
            if needs_flow(&boxes) {
                let (lines, fills_width) =
                    pool.with_unclamped(lookup.unclamped_hash, |window_text| {
                        let shaper = Shaper {
                            window_text,
                            fonts: &self.text_system,
                            inherited_line_height: explicit_line_height,
                        };
                        let (flow_lines, fills_width) = shaper.paragraph(
                            &text,
                            &runs,
                            &boxes,
                            (width < f32::MAX).then_some(width),
                            paragraph.max_lines.max(0) as usize,
                            paragraph.ellipsize != 3,
                        );
                        let bytes: usize =
                            flow_lines.iter().map(flow::FlowLine::approx_bytes).sum();
                        let rows: usize = flow_lines.iter().map(flow::FlowLine::row_count).sum();
                        ((flow_lines, fills_width), bytes, rows)
                    });
                (
                    lines.into_iter().map(ParagraphLine::Flow).collect(),
                    fills_width,
                )
            } else {
                self.wrapped_lines(
                    paragraph,
                    &mut pool,
                    lookup.unclamped_hash,
                    text,
                    runs,
                    width,
                    explicit_line_height,
                )
            }
        };

        let measured_width = lines.iter().map(ParagraphLine::width).fold(0.0, f32::max);
        let mut measured_height: f32 = lines.iter().map(ParagraphLine::height).sum();
        if paragraph.measure_empty_line {
            let (base_font, font_size) = base_font_and_size(paragraph);
            let (ascent, descent) = font_extent(&self.text_system, &base_font, font_size);
            measured_height =
                explicit_line_height.unwrap_or_else(|| natural_line_height(ascent, descent));
        }

        let visual_lines = lines.iter().map(ParagraphLine::row_count).sum();
        let align = text_align(resolve_alignment(paragraph.text_align));
        let final_width = if fills_width && width < f32::MAX {
            width
        } else {
            measured_width.min(width)
        };
        let attachments = if attachment_count > 0 {
            let mut slots = vec![
                AttachmentFlat {
                    clipped: true,
                    ..Default::default()
                };
                attachment_count
            ];
            let container_width = if width < f32::MAX { width } else { final_width };
            let mut line_top = 0.0f32;
            for line in &lines {
                line.collect_attachments(line_top, align, container_width, &mut slots);
                line_top += line.height();
            }
            slots
        } else {
            Vec::new()
        };
        let shaped = Arc::new(ShapedParagraph {
            lines,
            attachments,
            width: final_width,
            height: measured_height,
            visual_lines,
            text_align: align,
            font_generation: lookup.font_generation,
        });
        self.keep(&lookup, shaped.clone());
        shaped
    }

    /// The paragraph shaped and wrapped by GPUI at the size of its first run, and
    /// whether horizontal truncation should fill the available width.
    #[allow(clippy::too_many_arguments)]
    fn wrapped_lines(
        &self,
        paragraph: &ParagraphFlat,
        pool: &mut ShaperPool,
        unclamped_hash: u64,
        text: String,
        runs: Vec<TextRun>,
        width: f32,
        explicit_line_height: Option<f32>,
    ) -> (Vec<ParagraphLine>, bool) {
        let (base_font, font_size) = base_font_and_size(paragraph);
        let max_lines = paragraph.max_lines.max(0) as usize;
        let wrap_width = (width < f32::MAX).then_some(width);
        let text = SharedString::from(text);
        let shape = |window: &gpui::WindowTextSystem,
                     text: SharedString,
                     runs: &[TextRun],
                     width: Option<f32>,
                     clamp: Option<usize>| {
            window
                .shape_text(text, px(font_size), runs, width.map(px), clamp)
                .unwrap_or_default()
        };
        let measure_wrapped = |lines: &[gpui::WrappedLine], decoration_runs: usize| {
            let bytes: usize = lines
                .iter()
                .map(|line| wrapped_line_bytes(line, decoration_runs))
                .sum();
            let wraps: usize = lines.iter().map(|line| line.wrap_boundaries.len()).sum();
            (bytes, wraps)
        };

        let run_decorations = count_decoration_runs(&runs);
        let (shaped_lines, decoration_runs, fills_width) = if max_lines == 0 || text.is_empty() {
            let lines = pool.with_unclamped(unclamped_hash, |window| {
                let lines = shape(window, text, &runs, wrap_width, None);
                let (bytes, wraps) = measure_wrapped(&lines, run_decorations);
                (lines.into_vec(), bytes, wraps)
            });
            (lines, run_decorations, false)
        } else {
            let roomy = wrap_width.map(|w| w + ROUNDING_SLACK);
            let (whole, needs_clamp, tight_whole) = pool.with_unclamped(unclamped_hash, |window| {
                let whole = shape(window, text.clone(), &runs, roomy, None);
                let (bytes, wraps) = measure_wrapped(&whole, run_decorations);
                if total_rows(&whole) <= max_lines {
                    return ((whole.into_vec(), false, None), bytes, wraps);
                }
                let tight = if max_lines > 1 && wrap_width.is_some() {
                    Some(shape(window, text.clone(), &runs, wrap_width, None).into_vec())
                } else {
                    None
                };
                ((whole.into_vec(), true, tight), bytes, wraps)
            });
            if !needs_clamp {
                (whole, run_decorations, false)
            } else {
                let reference = tight_whole.as_deref().unwrap_or(&whole);
                let clamped = clamp_wrapped_lines(
                    &self.text_system,
                    pool,
                    &text,
                    &runs,
                    reference,
                    wrap_width,
                    max_lines,
                    paragraph.ellipsize,
                    font_size,
                );
                (clamped.lines, clamped.decoration_runs, clamped.fills_width)
            }
        };

        let lines = shaped_lines
            .into_iter()
            .map(|line| {
                let extent = if line.runs().is_empty() {
                    font_extent(&self.text_system, &base_font, font_size)
                } else {
                    content_extent(
                        &self.text_system,
                        line.ascent(),
                        line.descent(),
                        line.runs(),
                        font_size,
                    )
                };
                let line_height =
                    explicit_line_height.unwrap_or_else(|| natural_line_height(extent.0, extent.1));
                ParagraphLine::Wrapped(WrappedRows {
                    line,
                    line_height,
                    extent,
                    decoration_runs,
                })
            })
            .collect();
        (lines, fills_width)
    }
}

pub fn install_measure_handler(cx: &mut App) {
    let service = TEXT_SERVICE
        .get_or_init(|| Arc::new(TextService::new(cx.text_system().clone())))
        .clone();
    let idle_task = spawn_idle_trim_task(service.clone(), cx.background_executor().clone());
    cx.set_global(TextIdleTrimTask(idle_task));
    let lines_service = service.clone();
    let _ = rn_gpui_sys::LINES_HANDLER.set(Box::new(move |paragraph, width| {
        measure_lines(&lines_service, paragraph, width)
    }));
    let prepare_service = service.clone();
    let _ = rn_gpui_sys::PREPARE_HANDLER.set(Box::new(move |paragraph, width| {
        let shaped = prepare_service.shape(paragraph, width);
        let scale = device_scale();
        (
            shaped.clone() as Arc<dyn std::any::Any + Send + Sync>,
            MeasureResult {
                width: shaped.width,
                height: (shaped.height * scale).round() / scale,
                attachments: shaped.attachments.clone(),
            },
        )
    }));
    let _ = rn_gpui_sys::MEASURE_HANDLER.set(Box::new(move |paragraph, width, _height| {
        let shaped = service.shape(paragraph, width);
        let scale = device_scale();
        MeasureResult {
            width: shaped.width,
            height: (shaped.height * scale).round() / scale,
            attachments: shaped.attachments.clone(),
        }
    }));
}

/// How a piece of text is set, for a host component that measures it.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// The font family or CSS font list; empty for the default UI font.
    pub family: String,
    pub size: f32,
    /// 100 to 900.
    pub weight: u16,
    pub italic: bool,
    /// Zero for the font's own line height.
    pub line_height: f32,
    pub letter_spacing: f32,
    /// Lines to show before cutting the text short, zero for all.
    pub max_lines: u32,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            family: String::new(),
            size: 14.0,
            weight: 400,
            italic: false,
            line_height: 0.0,
            letter_spacing: 0.0,
            max_lines: 0,
        }
    }
}

/// What a text takes once set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextExtent {
    pub width: f32,
    pub height: f32,
}

/// Sets `text` in `style`, wrapped to `max_width` when given, and returns the
/// room it takes, with the rounding Fabric's own text gets. Safe from the layout
/// thread. `None` before the text system exists, which is before the app starts.
pub fn measure_text(text: &str, style: &TextStyle, max_width: Option<f32>) -> Option<TextExtent> {
    let service = TEXT_SERVICE.get()?;
    let paragraph = ParagraphFlat {
        fragments: vec![TextFragmentFlat {
            text: text.to_string(),
            font_family: style.family.clone(),
            font_size: style.size,
            font_weight: style.weight,
            italic: style.italic,
            line_height: style.line_height,
            letter_spacing: style.letter_spacing,
            ..Default::default()
        }],
        max_lines: style.max_lines as i32,
        ..Default::default()
    };
    let shaped = service.shape(&paragraph, max_width.unwrap_or(f32::MAX));
    let scale = device_scale();
    Some(TextExtent {
        width: shaped.width,
        height: (shaped.height * scale).round() / scale,
    })
}

/// One styled run inside a [`RichParagraph`].
#[derive(Clone, Debug, PartialEq)]
pub struct RichTextRun {
    pub text: String,
    /// Font family or CSS font list; empty uses the default UI font.
    pub family: String,
    pub size: f32,
    /// 100 to 900.
    pub weight: u16,
    pub italic: bool,
    /// ARGB text color.
    pub color: u32,
    /// ARGB background highlight, or `0` for none.
    pub background_color: u32,
    /// Zero for the font's own line height.
    pub line_height: f32,
    pub letter_spacing: f32,
    pub underline: bool,
    pub strikethrough: bool,
}

impl Default for RichTextRun {
    fn default() -> Self {
        Self {
            text: String::new(),
            family: String::new(),
            size: 14.0,
            weight: 400,
            italic: false,
            color: 0xFF00_0000,
            background_color: 0,
            line_height: 0.0,
            letter_spacing: 0.0,
            underline: false,
            strikethrough: false,
        }
    }
}

/// Paragraph alignment for [`RichParagraph`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RichTextAlign {
    #[default]
    Natural,
    Left,
    Center,
    Right,
    Start,
    End,
}

/// Multi-run styled text shaped, painted, and hit-tested through `rn-gpui`'s text service.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RichParagraph {
    pub runs: Vec<RichTextRun>,
    pub text_align: RichTextAlign,
    /// Lines to show before truncating, or `0` for unlimited.
    pub max_lines: u32,
}

impl RichParagraph {
    fn to_flat(&self) -> ParagraphFlat {
        let text_align = match self.text_align {
            RichTextAlign::Natural => 0,
            RichTextAlign::Left => 1,
            RichTextAlign::Center => 2,
            RichTextAlign::Right => 3,
            RichTextAlign::Start => 5,
            RichTextAlign::End => 6,
        };
        ParagraphFlat {
            fragments: self
                .runs
                .iter()
                .map(|run| TextFragmentFlat {
                    text: run.text.clone(),
                    font_family: run.family.clone(),
                    font_size: run.size,
                    font_weight: run.weight,
                    italic: run.italic,
                    color: run.color,
                    line_height: run.line_height,
                    letter_spacing: run.letter_spacing,
                    underline: run.underline,
                    strikethrough: run.strikethrough,
                    background_color: run.background_color,
                    ..Default::default()
                })
                .collect(),
            max_lines: self.max_lines as i32,
            text_align,
            ..Default::default()
        }
    }
}

/// Shapes `paragraph` wrapped to `max_width` when given and returns its extent
/// using Fabric's exact text shaping and device-scale height rounding.
pub fn measure_rich_text(paragraph: &RichParagraph, max_width: Option<f32>) -> Option<TextExtent> {
    let service = TEXT_SERVICE.get()?;
    let flat = paragraph.to_flat();
    let shaped = service.shape(&flat, max_width.unwrap_or(f32::MAX));
    let scale = device_scale();
    Some(TextExtent {
        width: shaped.width,
        height: (shaped.height * scale).round() / scale,
    })
}

/// Builds a GPUI element that paints `paragraph` at `width` x `height`.
pub fn rich_text_element(paragraph: &RichParagraph, width: f32, height: f32) -> gpui::Canvas<()> {
    paragraph_element(&paragraph.to_flat(), width, height, None)
}

/// Returns the UTF-8 byte offset inside `paragraph` closest to `(x, y)` at `width`.
pub fn rich_text_index_at(paragraph: &RichParagraph, width: f32, x: f32, y: f32) -> Option<usize> {
    text_index_at(&paragraph.to_flat(), width, x.max(0.0), y)
}

/// Returns `(x, y, width, height)` rectangles covering UTF-8 byte `range` inside `paragraph`.
pub fn rich_text_range_rects(
    paragraph: &RichParagraph,
    width: f32,
    range: std::ops::Range<usize>,
) -> Vec<(f32, f32, f32, f32)> {
    text_range_rects(&paragraph.to_flat(), width, range)
}

/// The height of the paragraph laid out on one line, or 0 when it is empty.
pub(crate) fn single_line_height(paragraph: &ParagraphFlat) -> f32 {
    TEXT_SERVICE
        .get()
        .map_or(0.0, |service| service.shape(paragraph, f32::MAX).height)
}

/// Every laid-out row of the paragraph, as `onTextLayout` reports them.
fn measure_lines(service: &TextService, paragraph: &ParagraphFlat, width: f32) -> Vec<LineFlat> {
    let shaped = service.shape(paragraph, width);
    let mut rows = Vec::with_capacity(shaped.visual_lines);
    let mut top = 0.0f32;
    for line in &shaped.lines {
        for row in line.rows() {
            rows.push(LineFlat {
                text: row.text,
                x: row.x,
                y: top + row.y,
                width: row.width,
                height: row.height,
                ascender: row.ascent,
                descender: row.descent,
                cap_height: row.ascent * 0.7,
                x_height: row.ascent * 0.5,
            });
        }
        top += line.height();
    }
    rows
}

/// A paragraph shaped for a width, ready to paint into a box.
pub(crate) struct ParagraphPainter {
    shaped: Arc<ShapedParagraph>,
    shadow: Option<Vec<ShadowLayer>>,
    reach: f32,
}

impl ParagraphPainter {
    pub(crate) fn new(
        paragraph: &ParagraphFlat,
        width: f32,
        height: f32,
        prepared: Option<&PreparedParagraph>,
    ) -> Self {
        let shaped = prepared
            .filter(|prepared| prepared.fits(width))
            .map(|prepared| prepared.shaped.clone())
            .or_else(|| {
                TEXT_SERVICE
                    .get()
                    .map(|service| service.shape(paragraph, width))
            })
            .unwrap_or_else(|| {
                Arc::new(ShapedParagraph {
                    lines: Vec::new(),
                    attachments: Vec::new(),
                    visual_lines: 0,
                    width,
                    height,
                    text_align: text_align(resolve_alignment(paragraph.text_align)),
                    font_generation: TEXT_SERVICE.get().map_or(0, |s| s.font_generation()),
                })
            });
        log::debug!(
            "[text] cached shape: {:.1}x{:.1} at width {:.1}; mounted {:.1}x{:.1}; {} hard lines",
            shaped.width,
            shaped.height,
            width,
            width,
            height,
            shaped.lines.len()
        );
        let shadow = (paragraph.shadow_color >> 24 != 0).then(|| shadow_layers(paragraph, width));
        let reach = paragraph.shadow_radius.max(0.0)
            + paragraph.shadow_dx.abs().max(paragraph.shadow_dy.abs());
        Self {
            shaped,
            shadow,
            reach,
        }
    }

    /// Paints the text and its shadow, clipped to `bounds` (the shadow to
    /// `bounds` grown by its reach).
    pub(crate) fn paint(
        &self,
        bounds: gpui::Bounds<gpui::Pixels>,
        window: &mut gpui::Window,
        cx: &mut App,
    ) {
        let reach = self.reach;
        if let Some(layers) = self.shadow.as_ref() {
            let wide = gpui::Bounds {
                origin: bounds.origin - point(px(reach), px(reach)),
                size: gpui::size(
                    bounds.size.width + px(reach * 2.0),
                    bounds.size.height + px(reach * 2.0),
                ),
            };
            window.with_content_mask(Some(ContentMask { bounds: wide }), |window| {
                for layer in layers {
                    for (dx, dy) in &layer.offsets {
                        let origin = bounds.origin
                            + point(px(paragraph_dx(layer, *dx)), px(paragraph_dy(layer, *dy)));
                        paint_lines(&layer.shaped, origin, wide, window, cx);
                    }
                }
            });
        }
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            paint_lines(&self.shaped, bounds.origin, bounds, window, cx);
        });
    }
}

pub fn paragraph_element(
    paragraph: &ParagraphFlat,
    width: f32,
    height: f32,
    prepared: Option<&PreparedParagraph>,
) -> gpui::Canvas<()> {
    let painter = ParagraphPainter::new(paragraph, width, height, prepared);
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| painter.paint(bounds, window, cx),
    )
    .w(px(width.max(0.0)))
    .h(px(height.max(0.0)))
}

/// A painter with where its box sits in the node and how big it is.
pub(crate) type ParagraphOverlayParts = (
    ParagraphPainter,
    gpui::Point<gpui::Pixels>,
    gpui::Size<gpui::Pixels>,
);

/// `child` with a paragraph painted over it at `offset` from its top-left
/// corner, the way a text child would be painted last, without a layout node.
pub(crate) struct ParagraphOverlay {
    child: gpui::AnyElement,
    painter: ParagraphPainter,
    offset: gpui::Point<gpui::Pixels>,
    size: gpui::Size<gpui::Pixels>,
    /// Whether the text is clipped to the child's box, as the child's own
    /// `overflow: hidden` would clip a text child.
    clip: bool,
}

impl ParagraphOverlay {
    pub(crate) fn new(
        child: impl IntoElement,
        painter: ParagraphPainter,
        offset: gpui::Point<gpui::Pixels>,
        size: gpui::Size<gpui::Pixels>,
        clip: bool,
    ) -> Self {
        Self {
            child: child.into_any_element(),
            painter,
            offset,
            size,
            clip,
        }
    }
}

impl IntoElement for ParagraphOverlay {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl gpui::Element for ParagraphOverlay {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut gpui::Window,
        cx: &mut App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: gpui::Bounds<gpui::Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut gpui::Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<gpui::Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut gpui::Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
        let text = gpui::Bounds {
            origin: bounds.origin + self.offset,
            size: self.size,
        };
        if self.clip {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                self.painter.paint(text, window, cx)
            });
        } else {
            self.painter.paint(text, window, cx);
        }
    }
}

/// The paragraph's text as the shaper sees it, fragments joined.
pub(crate) fn paragraph_text(paragraph: &ParagraphFlat) -> String {
    paragraph.fragments.iter().map(fragment_text).collect()
}

/// The paragraph's plain text with inline attachment placeholders omitted.
pub(crate) fn paragraph_plain_text(paragraph: &ParagraphFlat) -> String {
    paragraph
        .fragments
        .iter()
        .filter(|fragment| !fragment.is_attachment)
        .map(|fragment| fragment.text.as_str())
        .collect()
}

/// The copyable text covered by `range`, omitting inline attachment placeholders.
pub(crate) fn selected_paragraph_text(
    paragraph: &ParagraphFlat,
    range: std::ops::Range<usize>,
) -> Option<String> {
    let mut out = String::new();
    let mut offset = 0usize;
    for fragment in &paragraph.fragments {
        let shown = fragment_text(fragment);
        let end = offset + shown.len();
        if !fragment.is_attachment {
            let start = range.start.max(offset);
            let stop = range.end.min(end);
            if start < stop {
                let local_start = start - offset;
                let local_end = stop - offset;
                if shown.is_char_boundary(local_start) && shown.is_char_boundary(local_end) {
                    out.push_str(&shown[local_start..local_end]);
                }
            }
        }
        offset = end;
    }
    (!out.is_empty()).then_some(out)
}

/// The byte offset in the paragraph's text closest to a point in its box. A
/// point below the text answers with the end of its last row.
pub(crate) fn text_index_at(
    paragraph: &ParagraphFlat,
    width: f32,
    x: f32,
    y: f32,
) -> Option<usize> {
    let shaped = TEXT_SERVICE.get()?.shape(paragraph, width);
    let mut top = 0.0f32;
    let mut offset = 0usize;
    let last = shaped.lines.len().checked_sub(1)?;
    for (index, line) in shaped.lines.iter().enumerate() {
        let height = line.height();
        if y < top + height || index == last {
            let within = line.closest_index(x, (y - top).max(0.0));
            return Some(offset + within.min(line.len()));
        }
        top += height;
        offset += line.len() + 1;
    }
    None
}

/// The rectangles `(x, y, width, height)` a byte range covers, row by row.
pub(crate) fn text_range_rects(
    paragraph: &ParagraphFlat,
    width: f32,
    range: std::ops::Range<usize>,
) -> Vec<(f32, f32, f32, f32)> {
    let mut rects = Vec::new();
    let Some(shaped) = TEXT_SERVICE
        .get()
        .map(|service| service.shape(paragraph, width))
    else {
        return rects;
    };
    let mut top = 0.0f32;
    let mut offset = 0usize;
    for line in &shaped.lines {
        let start = range.start.max(offset);
        let end = range.end.min(offset + line.len());
        if start < end || (range.start <= offset + line.len() && range.end > offset + line.len()) {
            let from = start.saturating_sub(offset).min(line.len());
            let to = end.saturating_sub(offset).min(line.len());
            // A selection that runs on past this line's end covers its newline.
            let newline = range.end > offset + line.len();
            rects.extend(
                line.range_rects(from, to, newline, shaped.width)
                    .into_iter()
                    .map(|(x, y, width, height)| (x, top + y, width, height)),
            );
        }
        top += line.height();
        offset += line.len() + 1;
    }
    rects
}

/// One alpha of a blurred shadow: the shaped text in that alpha and the offsets
/// it is painted at.
struct ShadowLayer {
    shaped: Arc<ShapedParagraph>,
    offsets: Vec<(f32, f32)>,
    base: (f32, f32),
}

fn paragraph_dx(layer: &ShadowLayer, offset: f32) -> f32 {
    layer.base.0 + offset
}

fn paragraph_dy(layer: &ShadowLayer, offset: f32) -> f32 {
    layer.base.1 + offset
}

/// A Gaussian-weighted blur of the text's shadow, drawn as the text repeated on
/// rings around the shadow's position. Each ring is painted in the alpha that,
/// composited over every sample, leaves the shadow's own alpha where all of
/// them overlap, so a thick glyph keeps its colour and a thin one fades out.
fn shadow_layers(paragraph: &ParagraphFlat, width: f32) -> Vec<ShadowLayer> {
    let Some(service) = TEXT_SERVICE.get() else {
        return Vec::new();
    };
    let alpha = ((paragraph.shadow_color >> 24) as f32 / 255.0).min(0.999);
    let rgb = paragraph.shadow_color & 0x00FF_FFFF;
    let radius = paragraph.shadow_radius.max(0.0);
    let base = (paragraph.shadow_dx, paragraph.shadow_dy);
    // (distance from the centre, number of samples on that ring)
    let mut rings: Vec<(f32, usize)> = vec![(0.0, 1)];
    if radius > 0.0 {
        const RINGS: usize = 4;
        for ring in 1..=RINGS {
            rings.push((radius * ring as f32 / RINGS as f32, 6 * ring));
        }
    }
    let sigma = (radius / 2.0).max(0.001);
    let weight = |distance: f32| (-(distance * distance) / (2.0 * sigma * sigma)).exp();
    let total: f32 = rings
        .iter()
        .map(|(distance, count)| weight(*distance) * *count as f32)
        .sum();
    rings
        .iter()
        .enumerate()
        .filter_map(|(index, (distance, count))| {
            let ring_alpha = if radius > 0.0 {
                1.0 - (1.0 - alpha).powf(weight(*distance) / total)
            } else {
                alpha
            };
            let color = (((ring_alpha * 255.0).round().max(1.0) as u32) << 24) | rgb;
            let mut flat = paragraph.clone();
            for fragment in &mut flat.fragments {
                fragment.color = color;
            }
            let offsets = (0..*count)
                .map(|point_index| {
                    let angle = std::f32::consts::TAU * point_index as f32 / *count as f32
                        + index as f32 * 0.5;
                    (distance * angle.cos(), distance * angle.sin())
                })
                .collect();
            Some(ShadowLayer {
                shaped: service.shape(&flat, width),
                offsets,
                base,
            })
        })
        .collect()
}

fn paint_lines(
    shaped: &ShapedParagraph,
    origin: gpui::Point<gpui::Pixels>,
    bounds: gpui::Bounds<gpui::Pixels>,
    window: &mut gpui::Window,
    cx: &mut App,
) {
    let mut y = origin.y;
    for line in &shaped.lines {
        line.paint(point(origin.x, y), shaped.text_align, bounds, window, cx);
        y += px(line.height());
    }
}

#[cfg(test)]
mod font_name_tests {
    use super::normalized_font_name;

    #[test]
    fn a_windows_font_reference_names_the_family_after_the_hash() {
        assert_eq!(
            normalized_font_name("/Assets/MaterialIcons-Regular.ttf#Material Icons"),
            normalized_font_name("Material Icons")
        );
    }

    #[test]
    fn a_plain_family_is_unchanged() {
        assert_eq!(normalized_font_name("Material Icons"), "materialicons");
    }
}

#[cfg(test)]
mod rich_text_tests {
    use super::{
        install_measure_handler, line::ParagraphLine, measure_lines, measure_rich_text,
        rich_text_element, rich_text_index_at, rich_text_range_rects, RichParagraph, RichTextAlign,
        RichTextRun, TEXT_SERVICE,
    };
    use gpui::IntoElement;

    fn sample_paragraph() -> RichParagraph {
        RichParagraph {
            runs: vec![
                RichTextRun {
                    text: "Hello ".to_string(),
                    size: 15.0,
                    color: 0xFF11_1111,
                    ..Default::default()
                },
                RichTextRun {
                    text: "bold italic link".to_string(),
                    size: 15.0,
                    weight: 700,
                    italic: true,
                    underline: true,
                    color: 0xFF00_66CC,
                    ..Default::default()
                },
                RichTextRun {
                    text: " and ".to_string(),
                    size: 15.0,
                    color: 0xFF11_1111,
                    ..Default::default()
                },
                RichTextRun {
                    text: "inline_code".to_string(),
                    family: "monospace".to_string(),
                    size: 15.0,
                    color: 0xFF22_2222,
                    background_color: 0xFFEF_F0F2,
                    ..Default::default()
                },
            ],
            text_align: RichTextAlign::Left,
            max_lines: 0,
        }
    }

    #[gpui::test]
    fn multi_run_measures_and_wraps_within_max_width(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let paragraph = sample_paragraph();
        let unconstrained = measure_rich_text(&paragraph, None).expect("text service installed");
        let wrapped = measure_rich_text(&paragraph, Some(90.0)).expect("text service installed");
        assert!(unconstrained.width > 90.0);
        assert!(wrapped.width <= 90.0 + 0.5);
        assert!(wrapped.height > unconstrained.height);
    }

    #[gpui::test]
    fn range_rects_and_index_at_locate_middle_run(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let paragraph = RichParagraph {
            runs: vec![
                RichTextRun {
                    text: "Prefix ".to_string(),
                    size: 15.0,
                    ..Default::default()
                },
                RichTextRun {
                    text: "target".to_string(),
                    size: 15.0,
                    underline: true,
                    color: 0xFF00_66CC,
                    ..Default::default()
                },
                RichTextRun {
                    text: " suffix".to_string(),
                    size: 15.0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let extent = measure_rich_text(&paragraph, Some(300.0)).expect("text service installed");
        let rects = rich_text_range_rects(&paragraph, extent.width.max(1.0), 7..13);
        assert_eq!(rects.len(), 1);
        let (x, y, w, h) = rects[0];
        assert!(w > 0.0 && h > 0.0);
        let hit = rich_text_index_at(&paragraph, extent.width.max(1.0), x + w * 0.5, y + h * 0.5)
            .expect("index hit inside target rect");
        assert!(
            (7..=13).contains(&hit),
            "expected index in 7..=13, got {hit}"
        );
    }

    fn run(text: &str, size: f32) -> RichTextRun {
        RichTextRun {
            text: text.to_string(),
            size,
            ..Default::default()
        }
    }

    fn code_run(text: &str, size: f32) -> RichTextRun {
        RichTextRun {
            family: "monospace".to_string(),
            ..run(text, size)
        }
    }

    fn paragraph(runs: Vec<RichTextRun>) -> RichParagraph {
        RichParagraph {
            runs,
            text_align: RichTextAlign::Left,
            max_lines: 0,
        }
    }

    fn width_of(runs: Vec<RichTextRun>) -> f32 {
        measure_rich_text(&paragraph(runs), None)
            .expect("text service installed")
            .width
    }

    fn height_of(runs: Vec<RichTextRun>, width: f32) -> f32 {
        measure_rich_text(&paragraph(runs), Some(width))
            .expect("text service installed")
            .height
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.6
    }

    #[gpui::test]
    fn a_run_is_shaped_at_its_own_font_size(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        for (prose, code) in [(15.0, 12.0), (24.0, 19.2)] {
            let mixed = width_of(vec![run("Use the ", prose), code_run("inline_code", code)]);
            let apart = width_of(vec![run("Use the ", prose)])
                + width_of(vec![code_run("inline_code", code)]);
            assert!(
                close(mixed, apart),
                "{prose}px prose with {code}px code is {mixed} wide, its parts add up to {apart}"
            );
            let all_prose = width_of(vec![run("Use the ", prose), code_run("inline_code", prose)]);
            assert!(mixed < all_prose - 1.0);
        }
    }

    #[gpui::test]
    fn the_font_size_of_a_later_run_is_not_the_first_runs(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let mixed = width_of(vec![code_run("inline_code", 12.0), run(" and more", 24.0)]);
        let apart =
            width_of(vec![code_run("inline_code", 12.0)]) + width_of(vec![run(" and more", 24.0)]);
        assert!(close(mixed, apart), "{mixed} against {apart}");
    }

    #[gpui::test]
    fn a_line_is_as_tall_as_its_tallest_run(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let small_first = height_of(vec![run("small ", 12.0), run("big", 24.0)], 1000.0);
        let big_only = height_of(vec![run("small big", 24.0)], 1000.0);
        let big_first = height_of(vec![run("big ", 24.0), run("small", 12.0)], 1000.0);
        assert!(
            close(small_first, big_only),
            "{small_first} against {big_only}"
        );
        assert!(close(big_first, big_only), "{big_first} against {big_only}");
    }

    #[gpui::test]
    fn a_long_span_in_a_smaller_run_wraps_across_lines(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let code = "averyveryveryverylongcodespanwithoutanyspaces";
        let mixed = paragraph(vec![
            run("See ", 15.0),
            code_run(code, 12.0),
            run(" for details", 15.0),
        ]);
        let extent = measure_rich_text(&mixed, Some(120.0)).expect("text service installed");
        assert!(extent.width <= 120.5, "{} wide", extent.width);
        let line = height_of(vec![run("See", 15.0)], 120.0);
        assert!(extent.height > line * 2.5, "{} tall", extent.height);

        let service = TEXT_SERVICE.get().expect("text service installed");
        let rows = measure_lines(service, &mixed.to_flat(), 120.0);
        let joined: String = rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(joined, format!("See {code} for details"));
        assert!(rows.len() >= 4, "{} rows", rows.len());
        for row in &rows {
            assert!(row.width <= 120.5, "{:?} is {} wide", row.text, row.width);
        }
        for pair in rows.windows(2) {
            assert!(pair[1].y > pair[0].y, "rows go down");
        }
        let inner = rows
            .iter()
            .find(|row| code.contains(row.text.as_str()) && row.text.len() > 8)
            .expect("a row of nothing but the code span");
        let alone = width_of(vec![code_run(&inner.text, 12.0)]);
        assert!(close(inner.width, alone), "{} against {alone}", inner.width);
    }

    #[gpui::test]
    fn runs_of_one_size_stay_on_the_single_size_path(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let service = TEXT_SERVICE.get().expect("text service installed");
        let uniform = paragraph(vec![run("Use ", 15.0), code_run("code", 15.0)]).to_flat();
        let mixed = paragraph(vec![run("Use ", 15.0), code_run("code", 12.0)]).to_flat();
        assert!(service
            .shape(&uniform, f32::MAX)
            .lines
            .iter()
            .all(|line| matches!(line, ParagraphLine::Wrapped(_))));
        assert!(service
            .shape(&mixed, f32::MAX)
            .lines
            .iter()
            .all(|line| matches!(line, ParagraphLine::Flow(_))));
    }

    #[gpui::test]
    fn a_mixed_paragraph_stops_at_max_lines_with_an_ellipsis(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let mut clamped = paragraph(vec![
            run("alpha beta gamma ", 15.0),
            code_run("delta epsilon zeta eta theta", 12.0),
        ]);
        clamped.max_lines = 2;
        let service = TEXT_SERVICE.get().expect("text service installed");
        let rows = measure_lines(service, &clamped.to_flat(), 100.0);
        assert_eq!(
            rows.len(),
            2,
            "{:?}",
            rows.iter().map(|row| &row.text).collect::<Vec<_>>()
        );
        assert!(
            rows[1].text.ends_with('…'),
            "{:?}",
            rows.iter().map(|row| &row.text).collect::<Vec<_>>()
        );
        assert!(rows.iter().all(|row| row.width <= 100.5));
        let extent = measure_rich_text(&clamped, Some(100.0)).expect("text service installed");
        assert!(close(extent.width, 100.0));
    }

    #[gpui::test]
    fn text_geometry_reads_the_rows_of_a_mixed_size_paragraph(cx: &mut gpui::TestAppContext) {
        use super::{CaretPlace, TextGeometry};
        cx.update(install_measure_handler);
        let mixed = paragraph(vec![
            run("Use ", 15.0),
            code_run("abcdefghijklmnop", 12.0),
            run(" and then some prose", 15.0),
        ]);
        let width = 110.0;
        let geometry =
            TextGeometry::shape(&mixed.to_flat(), width, 18.0).expect("text service installed");
        let rows = geometry.rows();
        assert!(rows.len() > 1, "the paragraph wraps at {width}");
        assert_eq!(rows[0].start, 0);
        assert_eq!(rows.last().map(|row| row.end), Some(mixed_len(&mixed)));
        for pair in rows.windows(2) {
            assert_eq!(pair[0].end, pair[1].start, "rows follow one another");
        }
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(geometry.x_in_row(index, row.start), 0.0);
            let right = geometry.x_in_row(index, row.end);
            assert!(
                right > 0.0 && right <= width + 1.0,
                "row {index} ends at {right}"
            );
            let from_start = geometry.place_at_x(index, 0.0);
            assert_eq!(from_start.offset, row.start);
            let from_end = geometry.place_at_x(index, right + 50.0);
            assert_eq!(from_end.offset, row.end);
            assert_eq!(
                geometry.row_of(CaretPlace {
                    offset: row.start,
                    upstream: false
                }),
                index
            );
        }
    }

    fn mixed_len(paragraph: &RichParagraph) -> usize {
        paragraph.runs.iter().map(|run| run.text.len()).sum()
    }

    #[gpui::test]
    fn hit_testing_follows_each_runs_own_advance(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let mixed = paragraph(vec![
            run("Use ", 15.0),
            code_run("abcdef", 12.0),
            run(" end", 15.0),
        ]);
        let width = width_of(vec![
            run("Use ", 15.0),
            code_run("abcdef", 12.0),
            run(" end", 15.0),
        ]);
        for char_ix in 4..10 {
            let rects = rich_text_range_rects(&mixed, width, char_ix..char_ix + 1);
            assert_eq!(rects.len(), 1);
            let (x, y, w, h) = rects[0];
            let advance = width_of(vec![code_run("a", 12.0)]);
            assert!(
                close(w, advance),
                "char {char_ix} is {w} wide, not {advance}"
            );
            let hit = rich_text_index_at(&mixed, width, x + w * 0.25, y + h * 0.5);
            assert_eq!(hit, Some(char_ix));
        }
    }

    // gpui has no `render_to_image` on Windows; the image comes back blank.
    #[cfg(all(feature = "visual-capture", not(windows)))]
    struct Page(std::sync::Arc<super::ShapedParagraph>);

    #[cfg(all(feature = "visual-capture", not(windows)))]
    impl gpui::Render for Page {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            use gpui::{canvas, div, ParentElement, Styled};
            let shaped = self.0.clone();
            div().size_full().bg(gpui::rgb(0xffffff)).child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        super::paint_lines(&shaped, bounds.origin, bounds, window, cx)
                    },
                )
                .size_full(),
            )
        }
    }

    /// The painted rows and columns `(left, top, right, bottom)` of `image` whose
    /// pixels `matches`, or `None` when none do.
    #[cfg(all(feature = "visual-capture", not(windows)))]
    fn ink(
        image: &image::RgbaImage,
        matches: impl Fn(&image::Rgba<u8>) -> bool,
    ) -> Option<(u32, u32, u32, u32)> {
        image
            .enumerate_pixels()
            .filter(|(_, _, pixel)| matches(pixel))
            .fold(None, |bounds, (x, y, _)| {
                let (left, top, right, bottom) = bounds.unwrap_or((x, y, x, y));
                Some((left.min(x), top.min(y), right.max(x), bottom.max(y)))
            })
    }

    #[cfg(all(feature = "visual-capture", not(windows)))]
    #[gpui::test]
    fn painted_runs_sit_on_one_baseline_each_at_its_own_size(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let service = cx.update(|cx| super::TextService::new(cx.text_system().clone()));
        let mixed = paragraph(vec![
            RichTextRun {
                color: 0xFF00_0000,
                ..run("HH", 40.0)
            },
            RichTextRun {
                color: 0xFFFF_0000,
                ..run("HH", 20.0)
            },
        ]);
        let window = cx.add_window(|_, _| Page(service.shape(&mixed.to_flat(), f32::MAX)));
        let image = cx
            .update_window(window.into(), |_, window, cx| {
                window.resize(gpui::size(gpui::px(300.0), gpui::px(120.0)));
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .expect("window")
            .expect("test rendering");
        let dark = ink(&image, |p| p[0] < 80 && p[1] < 80 && p[2] < 80);
        let red = ink(&image, |p| p[0] > 180 && p[1] < 90 && p[2] < 90);
        let (Some(dark), Some(red)) = (dark, red) else {
            let painted: std::collections::BTreeSet<_> = image
                .pixels()
                .filter(|pixel| pixel.0 != [255, 255, 255, 255])
                .map(|pixel| pixel.0)
                .take(2000)
                .collect();
            panic!(
                "no dark or red ink in a {}x{} image: dark {dark:?}, red {red:?}, {} colours that are not white, e.g. {:?}",
                image.width(),
                image.height(),
                painted.len(),
                painted.iter().take(6).collect::<Vec<_>>()
            );
        };
        let (dark_height, red_height) = (dark.3 - dark.1, red.3 - red.1);
        assert!(
            red_height * 3 < dark_height * 2,
            "20px caps are {red_height} tall, 40px caps {dark_height}"
        );
        assert!(
            red.3.abs_diff(dark.3) <= 1,
            "bottoms {} and {}",
            red.3,
            dark.3
        );
        assert!(red.0 > dark.2, "code starts after the prose");
    }

    #[gpui::test]
    fn rich_text_element_builds_canvas(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        let paragraph = sample_paragraph();
        let extent = measure_rich_text(&paragraph, Some(240.0)).expect("text service installed");
        let _element =
            rich_text_element(&paragraph, extent.width, extent.height).into_any_element();
    }
}

#[cfg(test)]
mod empty_line_tests {
    use super::{install_measure_handler, measure_text, TextGeometry, TextStyle};
    use rn_gpui_sys::ffi::{ParagraphFlat, TextFragmentFlat};

    fn shape_geometry(text: &str, family: &str, size: f32) -> TextGeometry {
        let paragraph = ParagraphFlat {
            fragments: vec![TextFragmentFlat {
                text: text.to_string(),
                font_family: family.to_string(),
                font_size: size,
                line_height: 0.0,
                font_weight: 400,
                color: 0xff00_0000,
                ..Default::default()
            }],
            ..Default::default()
        };
        TextGeometry::shape(&paragraph, 300.0, 0.0).expect("text service installed")
    }

    #[gpui::test]
    fn empty_lines_without_line_height_keep_active_font_height(cx: &mut gpui::TestAppContext) {
        cx.update(install_measure_handler);
        for (family, size) in [("", 15.0), ("monospace", 24.0)] {
            let style = TextStyle {
                family: family.to_string(),
                size,
                line_height: 0.0,
                ..Default::default()
            };
            let one_line = measure_text("a", &style, None)
                .expect("text service installed")
                .height;
            assert!(one_line > 1.0, "{family} at {size}px gave {one_line}");

            for (text, expected_lines) in [("", 1usize), ("a\n", 2), ("a\n\n\nb", 4)] {
                let measured = measure_text(text, &style, None)
                    .expect("text service installed")
                    .height;
                let expected = one_line * expected_lines as f32;
                assert!(
                    (measured - expected).abs() < 0.01,
                    "measure_text({text:?}, family={family:?}, size={size}) was {measured}, expected {expected}"
                );

                let geometry = shape_geometry(text, family, size);
                assert_eq!(geometry.rows().len(), expected_lines);
                for (index, row) in geometry.rows().iter().enumerate() {
                    assert!(
                        (row.height - one_line).abs() < 0.01,
                        "row {index} of {text:?} (family={family:?}, size={size}) was {}, expected {one_line}",
                        row.height
                    );
                }
                assert!(
                    (geometry.height() - expected).abs() < 0.01,
                    "geometry height of {text:?} (family={family:?}, size={size}) was {}, expected {expected}",
                    geometry.height()
                );
            }
        }
    }

    #[gpui::test]
    fn early_font_loads_queue_until_text_system_attaches(cx: &mut gpui::TestAppContext) {
        use super::{attach_font_text_system, load_or_queue_custom_font, FontLoaderState};
        use std::sync::Mutex;

        let state = Mutex::new(FontLoaderState::Pending(Vec::new()));
        assert!(!load_or_queue_custom_font(&state, "", b"fake"));
        assert!(!load_or_queue_custom_font(&state, "EarlyFont", b""));
        assert!(load_or_queue_custom_font(
            &state,
            "EarlyFont",
            b"font-bytes"
        ));

        {
            let guard = state.lock().unwrap();
            match &*guard {
                FontLoaderState::Pending(queue) => {
                    assert_eq!(queue.len(), 1);
                    assert_eq!(queue[0].0, "EarlyFont");
                }
                FontLoaderState::Ready(_) => panic!("expected pending queue before attach"),
            }
        }

        let text_system = cx.update(|cx| cx.text_system().clone());
        attach_font_text_system(&state, text_system);

        let guard = state.lock().unwrap();
        assert!(matches!(&*guard, FontLoaderState::Ready(_)));
    }
}

#[cfg(test)]
mod font_resolution_tests {
    use super::resolve_font_with;
    use super::{
        default_font_family, font_aliases, font_of, install_measure_handler,
        set_default_font_family, InstalledFonts, TextService, MONOSPACE_FAMILY, SERIF_FAMILY,
        SYSTEM_UI_FONT, TEXT_SERVICE,
    };
    use rn_gpui_sys::ffi::{ParagraphFlat, TextFragmentFlat};
    use std::collections::HashMap;
    use std::sync::Mutex;

    static FONT_STATE_LOCK: Mutex<()> = Mutex::new(());

    struct ResetDefaultFont;

    impl Drop for ResetDefaultFont {
        fn drop(&mut self) {
            set_default_font_family("");
        }
    }

    fn installed(names: &[&str]) -> InstalledFonts {
        InstalledFonts::from_names(names.iter().map(|name| (*name).to_string()).collect())
    }

    fn fragment(family: &str) -> TextFragmentFlat {
        TextFragmentFlat {
            text: "hello".to_string(),
            font_family: family.to_string(),
            font_size: 14.0,
            font_weight: 400,
            color: 0xFF00_0000,
            ..Default::default()
        }
    }

    fn paragraph(family: &str) -> ParagraphFlat {
        ParagraphFlat {
            fragments: vec![fragment(family)],
            ..Default::default()
        }
    }

    #[test]
    fn resolves_single_installed_font_case_insensitively() {
        let fonts = installed(&["JetBrains Mono", "Inter", MONOSPACE_FAMILY]);
        let aliases = HashMap::new();

        let exact = resolve_font_with("JetBrains Mono", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(exact.family.as_ref(), "JetBrains Mono");
        assert!(exact.fallbacks.is_none());

        let lower = resolve_font_with("jetbrains mono", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(lower.family.as_ref(), "JetBrains Mono");
        assert!(lower.fallbacks.is_none());
    }

    #[test]
    fn strips_matching_quotes_and_preserves_unmatched() {
        let fonts = installed(&["Fira Code", "Inter"]);
        let aliases = HashMap::new();

        let single = resolve_font_with("'Fira Code'", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(single.family.as_ref(), "Fira Code");

        let double = resolve_font_with("  \"Fira Code\"  ", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(double.family.as_ref(), "Fira Code");

        let unmatched = resolve_font_with("'Fira Code", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(unmatched.family.as_ref(), SYSTEM_UI_FONT);
    }

    #[test]
    fn resolves_comma_stack_with_missing_primary_and_deduped_fallbacks() {
        let fonts = installed(&["JetBrains Mono", "Symbols Nerd Font", MONOSPACE_FAMILY]);
        let aliases = HashMap::new();

        let font = resolve_font_with(
            "\"NoSuchFont\", 'jetbrains mono', 'SYMBOLS NERD FONT', jetbrains mono, ui-monospace, monospace",
            SYSTEM_UI_FONT,
            &fonts,
            &aliases,
        );
        assert_eq!(font.family.as_ref(), "JetBrains Mono");
        assert_eq!(
            font.fallbacks
                .as_ref()
                .map(|fb| fb.fallback_list().to_vec()),
            Some(vec![
                "Symbols Nerd Font".to_string(),
                MONOSPACE_FAMILY.to_string(),
            ])
        );
    }

    #[test]
    fn resolves_generic_css_and_rn_tokens() {
        let fonts = installed(&[MONOSPACE_FAMILY, SERIF_FAMILY]);
        let aliases = HashMap::new();

        for token in [
            "normal",
            "system-ui",
            "-apple-system",
            "BlinkMacSystemFont",
            "sans-serif",
            "",
        ] {
            let resolved = resolve_font_with(token, SYSTEM_UI_FONT, &fonts, &aliases);
            assert_eq!(
                resolved.family.as_ref(),
                SYSTEM_UI_FONT,
                "token {token:?} should resolve to {SYSTEM_UI_FONT}"
            );
        }

        for token in ["monospace", "ui-monospace"] {
            let resolved = resolve_font_with(token, SYSTEM_UI_FONT, &fonts, &aliases);
            assert_eq!(resolved.family.as_ref(), MONOSPACE_FAMILY);
        }

        let serif = resolve_font_with("serif", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(serif.family.as_ref(), SERIF_FAMILY);
    }

    #[test]
    fn monospace_fallback_never_hits_proportional_system_font() {
        let fonts = installed(&["Inter"]);
        let aliases = HashMap::new();

        let resolved = resolve_font_with(
            "\"NoSuchMono\", ui-monospace, monospace",
            SYSTEM_UI_FONT,
            &fonts,
            &aliases,
        );
        assert_eq!(resolved.family.as_ref(), MONOSPACE_FAMILY);
        assert_ne!(resolved.family.as_ref(), "Helvetica");
        assert_ne!(resolved.family.as_ref(), SYSTEM_UI_FONT);
    }

    #[test]
    fn passes_through_virtual_system_names() {
        let fonts = installed(&[]);
        let aliases = HashMap::new();

        assert_eq!(
            resolve_font_with(".SystemUIFont", SYSTEM_UI_FONT, &fonts, &aliases)
                .family
                .as_ref(),
            ".SystemUIFont"
        );
        assert_eq!(
            resolve_font_with(".AppleSystemUIFont", SYSTEM_UI_FONT, &fonts, &aliases)
                .family
                .as_ref(),
            ".AppleSystemUIFont"
        );
    }

    #[test]
    fn checks_font_aliases_before_generic_and_installed_matching() {
        let fonts = installed(&["CustomMono", MONOSPACE_FAMILY]);
        let mut aliases = HashMap::new();
        aliases.insert("MyAlias".to_string(), "CustomMono".to_string());
        aliases.insert("Whole, Alias".to_string(), "CustomMono".to_string());

        let token = resolve_font_with("'MyAlias', monospace", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(token.family.as_ref(), "CustomMono");
        assert_eq!(
            token
                .fallbacks
                .as_ref()
                .map(|fb| fb.fallback_list().to_vec()),
            Some(vec![MONOSPACE_FAMILY.to_string()])
        );

        let whole = resolve_font_with("Whole, Alias", SYSTEM_UI_FONT, &fonts, &aliases);
        assert_eq!(whole.family.as_ref(), "CustomMono");
    }

    #[gpui::test]
    fn set_default_font_family_overrides_empty_leaves_explicit_and_is_idempotent(
        cx: &mut gpui::TestAppContext,
    ) {
        let _guard = FONT_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = ResetDefaultFont;
        cx.update(install_measure_handler);

        set_default_font_family("");
        assert_eq!(default_font_family(), None);
        assert_eq!(font_of(&fragment("")).family.as_ref(), SYSTEM_UI_FONT);

        // Register a test alias so the font resolves deterministically on any OS.
        font_aliases()
            .write()
            .unwrap()
            .insert("TestUIFont".to_string(), "TestUIResolved".to_string());

        set_default_font_family("'TestUIFont', sans-serif");
        assert_eq!(
            default_font_family().as_deref(),
            Some("'TestUIFont', sans-serif")
        );
        assert_eq!(font_of(&fragment("")).family.as_ref(), "TestUIResolved");
        assert_eq!(font_of(&fragment("   ")).family.as_ref(), "TestUIResolved");
        assert_eq!(
            font_of(&fragment("monospace")).family.as_ref(),
            MONOSPACE_FAMILY
        );

        let service = TEXT_SERVICE.get().expect("text service installed");
        let probe = ParagraphFlat {
            fragments: vec![TextFragmentFlat {
                text: "__default_font_cache_eviction_probe__".to_string(),
                font_family: String::new(),
                font_size: 14.0,
                font_weight: 400,
                color: 0xFF00_0000,
                ..Default::default()
            }],
            ..Default::default()
        };
        service.shape(&probe, 300.0);
        let lookup_probe = super::ParagraphLookup::new(&probe, 300.0, service.font_generation());
        assert!(service
            .paragraphs
            .read()
            .unwrap()
            .get(&lookup_probe)
            .is_some());
        let gen_before = service.font_generation();

        // Same normalized string is a no-op: no cache clear, no generation bump.
        set_default_font_family("  'TestUIFont', sans-serif  ");
        assert_eq!(service.font_generation(), gen_before);
        assert!(service
            .paragraphs
            .read()
            .unwrap()
            .get(&lookup_probe)
            .is_some());

        // Changing the stack clears cached paragraphs and advances font generation.
        set_default_font_family("monospace");
        assert!(service.font_generation() > gen_before);
        assert!(service
            .paragraphs
            .read()
            .unwrap()
            .get(&lookup_probe)
            .is_none());
        assert_eq!(font_of(&fragment("")).family.as_ref(), MONOSPACE_FAMILY);

        // Resetting back to empty restores SYSTEM_UI_FONT.
        set_default_font_family("   ");
        assert_eq!(default_font_family(), None);
        assert_eq!(font_of(&fragment("")).family.as_ref(), SYSTEM_UI_FONT);

        font_aliases().write().unwrap().remove("TestUIFont");
    }

    #[test]
    fn default_fallback_preserves_platform_generic_when_installed_is_empty() {
        let fonts = installed(&[]);
        let aliases = HashMap::new();

        assert_eq!(
            resolve_font_with("MissingMono", MONOSPACE_FAMILY, &fonts, &aliases)
                .family
                .as_ref(),
            MONOSPACE_FAMILY
        );
        assert_eq!(
            resolve_font_with("MissingSerif", SERIF_FAMILY, &fonts, &aliases)
                .family
                .as_ref(),
            SERIF_FAMILY
        );
    }

    #[test]
    fn installed_font_cache_refreshes_on_invalidation() {
        let _guard = FONT_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        use gpui::{
            Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, LineLayout,
            NoopTextSystem, Pixels, PlatformTextSystem, RenderGlyphParams, Size, TextRenderingMode,
        };
        use std::borrow::Cow;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        struct DynamicFontSystem {
            names: Arc<Mutex<Vec<String>>>,
            queries: Arc<AtomicUsize>,
        }

        impl PlatformTextSystem for DynamicFontSystem {
            fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> gpui::Result<()> {
                self.names.lock().unwrap().push("AddedFont".to_string());
                Ok(())
            }
            fn all_font_names(&self) -> Vec<String> {
                self.queries.fetch_add(1, Ordering::Relaxed);
                self.names.lock().unwrap().clone()
            }
            fn font_id(&self, font: &Font) -> gpui::Result<FontId> {
                NoopTextSystem.font_id(font)
            }
            fn font_metrics(&self, font: FontId) -> FontMetrics {
                NoopTextSystem.font_metrics(font)
            }
            fn typographic_bounds(
                &self,
                font: FontId,
                glyph: GlyphId,
            ) -> gpui::Result<Bounds<f32>> {
                NoopTextSystem.typographic_bounds(font, glyph)
            }
            fn advance(&self, font: FontId, glyph: GlyphId) -> gpui::Result<Size<f32>> {
                NoopTextSystem.advance(font, glyph)
            }
            fn glyph_for_char(&self, font: FontId, ch: char) -> Option<GlyphId> {
                NoopTextSystem.glyph_for_char(font, ch)
            }
            fn glyph_raster_bounds(
                &self,
                params: &RenderGlyphParams,
            ) -> gpui::Result<Bounds<DevicePixels>> {
                NoopTextSystem.glyph_raster_bounds(params)
            }
            fn rasterize_glyph(
                &self,
                params: &RenderGlyphParams,
                bounds: Bounds<DevicePixels>,
            ) -> gpui::Result<(Size<DevicePixels>, Vec<u8>)> {
                NoopTextSystem.rasterize_glyph(params, bounds)
            }
            fn layout_line(&self, text: &str, size: Pixels, runs: &[FontRun]) -> LineLayout {
                NoopTextSystem.layout_line(text, size, runs)
            }
            fn recommended_rendering_mode(&self, font: FontId, size: Pixels) -> TextRenderingMode {
                NoopTextSystem.recommended_rendering_mode(font, size)
            }
        }

        let names = Arc::new(Mutex::new(vec!["InitialFont".to_string()]));
        let queries = Arc::new(AtomicUsize::new(0));
        let text_system = Arc::new(gpui::TextSystem::new(Arc::new(DynamicFontSystem {
            names,
            queries: queries.clone(),
        })));
        let service = TextService::new(text_system.clone());

        assert_eq!(service.installed_fonts().names, vec!["InitialFont"]);
        assert_eq!(queries.load(Ordering::Relaxed), 1);
        // Second call uses the cache without hitting platform all_font_names again.
        assert_eq!(service.installed_fonts().names, vec!["InitialFont"]);
        assert_eq!(queries.load(Ordering::Relaxed), 1);

        // Adding a font and invalidating refreshes the cached map and clears shaped paragraphs.
        service.shape(&paragraph("InitialFont"), 200.0);
        assert!(service.paragraph_entries() > 0);
        let gen_before = service.font_generation();

        text_system.add_fonts(vec![]).unwrap();
        service.invalidate_fonts();

        assert!(service.font_generation() > gen_before);
        assert_eq!(service.paragraph_entries(), 0);
        assert_eq!(
            service.installed_fonts().names,
            vec!["AddedFont", "InitialFont"]
        );
        assert_eq!(
            resolve_font_with(
                "addedfont",
                SYSTEM_UI_FONT,
                &service.installed_fonts(),
                &HashMap::new()
            )
            .family
            .as_ref(),
            "AddedFont"
        );
        assert_eq!(queries.load(Ordering::Relaxed), 2);
    }

    #[gpui::test]
    fn prepared_paragraph_is_invalidated_when_default_font_changes(cx: &mut gpui::TestAppContext) {
        let _guard = FONT_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _reset = ResetDefaultFont;
        cx.update(install_measure_handler);

        let service = TEXT_SERVICE.get().expect("text service installed");
        let shaped = service.shape(&paragraph(""), 200.0);
        let prepared = super::PreparedParagraph {
            shaped,
            width: 200.0,
            font_generation: service.font_generation(),
        };
        assert!(prepared.fits(200.0));

        set_default_font_family("monospace");
        assert!(!prepared.fits(200.0));
    }
}
