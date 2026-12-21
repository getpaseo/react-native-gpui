use super::{measure_lines, TextService};
use gpui::{
    Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, LineLayout, NoopTextSystem,
    Pixels, PlatformTextSystem, RenderGlyphParams, Size, TextRenderingMode,
};
use rn_gpui_sys::ffi::{ParagraphFlat, TextFragmentFlat};
use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// GPUI's test text system, counting the strings it is asked to shape and
/// setting each `spread` times as wide as its letters add up to. Single
/// characters are neither: truncation measures those one by one.
struct FakeTextSystem {
    shaped: Arc<AtomicUsize>,
    spread: f32,
}

impl PlatformTextSystem for FakeTextSystem {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> gpui::Result<()> {
        NoopTextSystem.add_fonts(fonts)
    }
    fn all_font_names(&self) -> Vec<String> {
        NoopTextSystem.all_font_names()
    }
    fn font_id(&self, font: &Font) -> gpui::Result<FontId> {
        NoopTextSystem.font_id(font)
    }
    fn font_metrics(&self, font: FontId) -> FontMetrics {
        NoopTextSystem.font_metrics(font)
    }
    fn typographic_bounds(&self, font: FontId, glyph: GlyphId) -> gpui::Result<Bounds<f32>> {
        NoopTextSystem.typographic_bounds(font, glyph)
    }
    fn advance(&self, font: FontId, glyph: GlyphId) -> gpui::Result<Size<f32>> {
        NoopTextSystem.advance(font, glyph)
    }
    fn glyph_for_char(&self, font: FontId, character: char) -> Option<GlyphId> {
        NoopTextSystem.glyph_for_char(font, character)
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
        let mut line = NoopTextSystem.layout_line(text, size, runs);
        if text.chars().count() > 1 {
            self.shaped.fetch_add(1, Ordering::Relaxed);
            line.width *= self.spread;
            for glyph in line.runs.iter_mut().flat_map(|run| &mut run.glyphs) {
                glyph.position.x *= self.spread;
            }
        }
        line
    }
    fn recommended_rendering_mode(&self, font: FontId, size: Pixels) -> TextRenderingMode {
        NoopTextSystem.recommended_rendering_mode(font, size)
    }
}

fn counting_service() -> (TextService, Arc<AtomicUsize>) {
    fake_service(1.0)
}

fn fake_service(spread: f32) -> (TextService, Arc<AtomicUsize>) {
    let shaped = Arc::new(AtomicUsize::new(0));
    let platform = Arc::new(FakeTextSystem {
        shaped: shaped.clone(),
        spread,
    });
    let text_system = Arc::new(gpui::TextSystem::new(platform));
    (TextService::new(text_system), shaped)
}

fn paragraph(runs: &[(&str, f32)], max_lines: i32, ellipsize: u8) -> ParagraphFlat {
    ParagraphFlat {
        fragments: runs
            .iter()
            .map(|(text, size)| TextFragmentFlat {
                text: (*text).to_string(),
                font_size: *size,
                font_weight: 400,
                color: 0xFF00_0000,
                ..Default::default()
            })
            .collect(),
        max_lines,
        ellipsize,
        ..Default::default()
    }
}

/// Everything a caller can read back from a paragraph shaped at `width`.
fn layout(service: &TextService, paragraph: &ParagraphFlat, width: f32) -> String {
    let shaped = service.shape(paragraph, width);
    let rows: Vec<_> = measure_lines(service, paragraph, width)
        .into_iter()
        .map(|row| {
            let box_ = (row.x, row.y, row.width, row.height);
            (row.text, box_, row.ascender, row.descender)
        })
        .collect();
    format!("{} {} {rows:?}", shaped.width, shaped.height)
}

#[test]
fn a_new_width_wraps_text_without_shaping_it_again() {
    let (service, shaped) = counting_service();
    let wrapped = paragraph(
        &[("alpha beta gamma delta epsilon zeta eta theta", 14.0)],
        0,
        0,
    );
    let row = paragraph(&[("a sidebar row that fits", 13.0)], 1, 0);
    let mixed = paragraph(&[("prose and ", 15.0), ("some_code", 12.0)], 2, 0);
    for step in 0..20 {
        service.shape(&wrapped, 200.0 - step as f32);
        service.shape(&row, 400.0 - step as f32);
        service.shape(&mixed, 500.0 - step as f32);
    }
    // One line each, and one for each size of the mixed paragraph.
    assert_eq!(shaped.load(Ordering::Relaxed), 4);
}

#[test]
fn a_truncated_row_is_shaped_again_only_when_its_cut_changes() {
    let (service, shaped) = counting_service();
    let row = paragraph(
        &[("a sidebar row that is much too long to fit", 13.0)],
        1,
        0,
    );
    let cuts: HashSet<String> = (0..40)
        .map(|step| {
            let rows = measure_lines(&service, &row, 200.0 - step as f32);
            assert_eq!(rows.len(), 1);
            rows[0].text.clone()
        })
        .collect();
    assert!(cuts.iter().all(|cut| cut.ends_with('…')), "{cuts:?}");
    assert_eq!(shaped.load(Ordering::Relaxed), 1 + cuts.len());
}

/// A width reached by dragging must lay out as it does the first time.
fn assert_reuse_matches_fresh(text_system: Arc<gpui::TextSystem>) {
    let prose = "The office staff affix fluffy waffles to the board -> != =>";
    let scripts = "中文段落需要换行，但不能在标点之前。 مرحبا بالعالم שלום 😀 é";
    let lines = "first line\n\nthird line, long enough to wrap\nlast";
    let mut paragraphs = Vec::new();
    for text in [prose, scripts, lines, "unbrokenunbrokenunbrokenunbroken"] {
        for max_lines in 0..=3 {
            for ellipsize in 0..=3 {
                paragraphs.push(paragraph(&[(text, 14.0)], max_lines, ellipsize));
            }
        }
    }
    for max_lines in 0..=2 {
        paragraphs.push(paragraph(
            // Right-to-left text is left out: GPUI cannot split a shaped line
            // of it between rows.
            &[
                (prose, 15.0),
                ("中文段落需要换行，但不能在标点之前。 😀 é", 12.0),
            ],
            max_lines,
            0,
        ));
    }
    let warm = TextService::new(text_system.clone());
    let narrowing = (0..30).map(|step| 320.0 - step as f32 * 7.5);
    let widths: Vec<f32> = narrowing
        .chain([60.0, 60.5, 61.0, 8.0, 900.0, 320.0, f32::MAX])
        .collect();
    for width in widths {
        for paragraph in &paragraphs {
            let fresh = TextService::new(text_system.clone());
            assert_eq!(
                layout(&warm, paragraph, width),
                layout(&fresh, paragraph, width),
                "{:?} at {width}, {} lines, ellipsize {}",
                paragraph.fragments[0].text,
                paragraph.max_lines,
                paragraph.ellipsize,
            );
        }
    }
}

#[test]
fn reused_lines_lay_out_as_fresh_ones_do() {
    assert_reuse_matches_fresh(counting_service().0.text_system);
}

// Truncation can keep all of a text that then wraps past the limit. The cut
// must still be laid out under it, at a width the whole text was wrapped to.
#[test]
fn a_cut_that_keeps_all_the_text_still_honours_the_line_limit() {
    let text = "aaaa aaaa";
    let whole = paragraph(&[(text, 14.0)], 0, 0);
    let row = paragraph(&[(text, 14.0)], 1, 0);
    let (warm, _) = fake_service(1.5);
    let width = warm.shape(&whole, f32::MAX).width * 0.8;
    warm.shape(&row, width - super::ROUNDING_SLACK);
    let (fresh, _) = fake_service(1.5);
    assert_eq!(layout(&warm, &row, width), layout(&fresh, &row, width));
    assert_eq!(measure_lines(&warm, &row, width).len(), 1);
}

// The platform's own shaper, for ligatures, bidi and fallback fonts.
#[cfg(all(feature = "visual-capture", not(windows)))]
#[gpui::test]
fn reused_platform_lines_lay_out_as_fresh_ones_do(cx: &mut gpui::TestAppContext) {
    cx.enable_rendering(gpui_platform::cpu_test_rendering());
    assert_reuse_matches_fresh(cx.update(|cx| cx.text_system().clone()));
}

#[test]
fn descenders_are_positive_and_an_emoji_line_is_as_tall_as_text() {
    let (service, _) = counting_service();
    let rows = |text| measure_lines(&service, &paragraph(&[(text, 15.0)], 0, 0), 300.0);
    let blank_between = rows("a\n\nb");
    let text = &blank_between[0];
    assert!(text.descender > 0.0, "{}", text.descender);
    for row in &blank_between {
        assert_eq!((row.height, row.descender), (text.height, text.descender));
    }
    for emoji in ["😀", "a😀"] {
        let row = &rows(emoji)[0];
        assert_eq!(
            (row.height, row.descender),
            (text.height, text.descender),
            "{emoji:?}"
        );
    }
}

#[test]
fn wrapped_line_approx_bytes_reflects_real_glyph_and_run_size() {
    let (service, _) = counting_service();
    let short = paragraph(&[("short line", 14.0)], 0, 0);
    let long_text = "alpha beta gamma delta epsilon zeta eta theta iota kappa ".repeat(10);
    let long = paragraph(&[(&long_text, 14.0)], 0, 0);

    let short_shaped = service.shape(&short, 300.0);
    let long_shaped = service.shape(&long, 220.0);

    let short_bytes = short_shaped.lines[0].approx_bytes();
    let long_bytes = long_shaped.lines[0].approx_bytes();
    assert!(
        long_bytes > 4_000,
        "expected wrapped ~570-char line to account > 4000 bytes, got {long_bytes}"
    );
    assert!(
        long_bytes > short_bytes * 4,
        "expected long line ({long_bytes} B) to far exceed short line ({short_bytes} B)"
    );
}

#[test]
fn text_service_bounds_total_memory_and_shapers_under_churn() {
    let (service, _) = counting_service();
    let base = "The quick brown fox jumps over the lazy dog while resizing panels and streaming responses. ";
    for i in 0..800 {
        let body = format!("message #{i}: {}", base.repeat(8));
        let p = paragraph(&[(&body, 14.0)], 0, 0);
        for width in [320.0, 300.0, 280.0, 260.0] {
            service.shape(&p, width);
        }
    }
    assert!(
        service.paragraph_entries() <= 2_048,
        "expected <= 2048 cached paragraphs, got {}",
        service.paragraph_entries()
    );
    assert!(
        service.total_cached_bytes() <= 16 << 20,
        "expected <= 16 MiB total text cache bytes, got {} bytes",
        service.total_cached_bytes()
    );
    assert!(
        service.shaper_count() <= 16,
        "expected tightly bounded WindowTextSystem shapers (<= 16), got {}",
        service.shaper_count()
    );

    service.trim_to_budget(2 << 20);
    assert_eq!(
        service.shaper_count(),
        0,
        "trim_to_budget should drop all retained WindowTextSystem shapers"
    );
    assert!(
        service.total_cached_bytes() <= 2 << 20,
        "trim_to_budget should shrink paragraph cache to <= 2 MiB, got {}",
        service.total_cached_bytes()
    );
}

#[test]
fn resize_drag_250_items_19_widths_avoids_reshaping() {
    let (service, shaped) = counting_service();
    let wrapped_paragraphs: Vec<_> = (0..50)
        .map(|i| {
            let text = format!(
                "Paragraph {i}: alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega."
            );
            paragraph(&[(&text, 14.0)], 0, 0)
        })
        .collect();
    let rows: Vec<_> = (0..200)
        .map(|i| {
            let text = format!(
                "Row {i}: workspace item label that may fit or truncate at narrower widths"
            );
            paragraph(&[(&text, 13.0)], 1, 0)
        })
        .collect();

    let widths: Vec<f32> = (0..19).map(|step| 420.0 - step as f32 * 10.0).collect();
    let start = std::time::Instant::now();
    let mut distinct_cuts = HashSet::new();
    for &width in &widths {
        for p in &wrapped_paragraphs {
            service.shape(p, width);
        }
        for (idx, row) in rows.iter().enumerate() {
            let lines = measure_lines(&service, row, width);
            if let Some(first) = lines.first() {
                if first.text.ends_with('…') {
                    distinct_cuts.insert((idx, first.text.clone()));
                }
            }
        }
    }
    let elapsed = start.elapsed();
    let total_shapes = shaped.load(Ordering::Relaxed);
    let expected_upper = 50 + 200 + distinct_cuts.len();
    eprintln!(
        "[bench] counting 19w x (50 wrapped + 200 rows): {elapsed:?}, shapes={total_shapes} (expected <= {expected_upper}, no-cache would be >= {})",
        19 * 250
    );
    assert!(
        total_shapes <= expected_upper,
        "expected <= {expected_upper} platform shapes across 19 widths, got {total_shapes}"
    );
}

#[cfg(all(feature = "visual-capture", not(windows)))]
#[gpui::test]
fn resize_drag_platform_shaping_benchmark(cx: &mut gpui::TestAppContext) {
    cx.enable_rendering(gpui_platform::cpu_test_rendering());
    let text_system = cx.update(|cx| cx.text_system().clone());
    let service = TextService::new(text_system);
    let wrapped_paragraphs: Vec<_> = (0..50)
        .map(|i| {
            let text = format!(
                "Paragraph {i}: alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega."
            );
            paragraph(&[(&text, 14.0)], 0, 0)
        })
        .collect();
    let rows: Vec<_> = (0..200)
        .map(|i| {
            let text = format!(
                "Row {i}: workspace item label that may fit or truncate at narrower widths"
            );
            paragraph(&[(&text, 13.0)], 1, 0)
        })
        .collect();
    let widths: Vec<f32> = (0..19).map(|step| 420.0 - step as f32 * 10.0).collect();

    let start = std::time::Instant::now();
    for &width in &widths {
        for p in &wrapped_paragraphs {
            service.shape(p, width);
        }
        for row in &rows {
            service.shape(row, width);
        }
    }
    let elapsed = start.elapsed();
    eprintln!(
        "[bench] platform 19w x (50 wrapped + 200 rows): {elapsed:?}, paragraphs={}, bytes={}, shapers={}",
        service.paragraph_entries(),
        service.total_cached_bytes(),
        service.shaper_count()
    );
    assert!(
        service.total_cached_bytes() <= 16 << 20,
        "cache exceeded 16 MiB: {} bytes",
        service.total_cached_bytes()
    );
    assert!(
        service.shaper_count() <= 16,
        "shapers exceeded bound: {}",
        service.shaper_count()
    );
}
