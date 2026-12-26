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

fn row_texts(rows: &[rn_gpui_sys::ffi::LineFlat]) -> Vec<&str> {
    rows.iter().map(|row| row.text.as_str()).collect()
}

#[test]
fn number_of_lines_1_tail_clamps_multiline_shell_command_to_one_row() {
    let (service, _) = counting_service();
    let command = "python3 - <<'PY'\nimport re, json\nfrom collections import Counter\n\npath = \"/home/user/...\"";
    let one_line_ref = service.shape(&paragraph(&[("python3 - <<'PY'", 14.0)], 0, 0), 500.0);

    let wide = paragraph(&[(command, 14.0)], 1, 0);
    let shaped = service.shape(&wide, 500.0);
    let rows = measure_lines(&service, &wide, 500.0);
    assert_eq!(
        shaped.visual_lines,
        1,
        "expected 1 visual line, rows={:?}",
        row_texts(&rows)
    );
    assert_eq!(rows.len(), 1, "expected 1 row, got {:?}", row_texts(&rows));
    assert_eq!(rows[0].text, "python3 - <<'PY'…");
    assert!(
        (shaped.height - one_line_ref.height).abs() < 0.01,
        "expected 1-line height {}, got {}",
        one_line_ref.height,
        shaped.height
    );

    // Narrow width: still 1 row, truncated within line 1 with ellipsis, no line 2 content.
    let narrow_shaped = service.shape(&wide, 90.0);
    let narrow_rows = measure_lines(&service, &wide, 90.0);
    assert_eq!(narrow_shaped.visual_lines, 1);
    assert_eq!(
        narrow_rows.len(),
        1,
        "narrow rows={:?}",
        row_texts(&narrow_rows)
    );
    assert!(
        narrow_rows[0].text.ends_with('…'),
        "narrow={:?}",
        narrow_rows[0].text
    );
    assert!(
        !narrow_rows[0].text.contains("import"),
        "leaked line 2: {:?}",
        narrow_rows[0].text
    );
    assert!((narrow_shaped.height - one_line_ref.height).abs() < 0.01);
}

#[test]
fn number_of_lines_1_tail_clamps_short_multiline_below_wrap_width() {
    let (service, _) = counting_service();
    let one_line = service.shape(&paragraph(&[("a", 14.0)], 0, 0), 300.0);
    let p = paragraph(&[("a\nb", 14.0)], 1, 0);
    let shaped = service.shape(&p, 300.0);
    let rows = measure_lines(&service, &p, 300.0);
    assert_eq!(shaped.visual_lines, 1, "rows={:?}", row_texts(&rows));
    assert_eq!(rows.len(), 1, "rows={:?}", row_texts(&rows));
    assert_eq!(rows[0].text, "a…");
    assert!((shaped.height - one_line.height).abs() < 0.01);
    assert!(
        shaped.width < 100.0,
        "short multiline clamp should not inflate width: {}",
        shaped.width
    );
}

#[test]
fn number_of_lines_1_clip_clamps_multiline_without_ellipsis() {
    let (service, _) = counting_service();
    let one_line = service.shape(&paragraph(&[("a", 14.0)], 0, 0), 300.0);
    let p = paragraph(&[("a\nb\nc", 14.0)], 1, 3);
    let shaped = service.shape(&p, 300.0);
    let rows = measure_lines(&service, &p, 300.0);
    assert_eq!(shaped.visual_lines, 1, "rows={:?}", row_texts(&rows));
    assert_eq!(rows.len(), 1, "rows={:?}", row_texts(&rows));
    assert_eq!(rows[0].text, "a");
    assert!(!rows[0].text.contains('…'));
    assert!((shaped.height - one_line.height).abs() < 0.01);
}

#[test]
fn number_of_lines_2_tail_clamps_three_lines_and_trailing_newline() {
    let (service, _) = counting_service();
    let two_line = service.shape(&paragraph(&[("a\nb", 14.0)], 0, 0), 300.0);

    for input in ["a\nb\nc", "a\nb\n"] {
        let p = paragraph(&[(input, 14.0)], 2, 0);
        let shaped = service.shape(&p, 300.0);
        let rows = measure_lines(&service, &p, 300.0);
        assert_eq!(
            shaped.visual_lines,
            2,
            "input={input:?} rows={:?}",
            row_texts(&rows)
        );
        assert_eq!(rows.len(), 2, "input={input:?} rows={:?}", row_texts(&rows));
        assert_eq!(rows[0].text, "a", "input={input:?}");
        assert_eq!(rows[1].text, "b…", "input={input:?}");
        assert!(
            (shaped.height - two_line.height).abs() < 0.01,
            "input={input:?} expected height {}, got {}",
            two_line.height,
            shaped.height
        );
    }

    // Trailing newline with max_lines = 1.
    let p1 = paragraph(&[("a\nb\n", 14.0)], 1, 0);
    let rows1 = measure_lines(&service, &p1, 300.0);
    assert_eq!(rows1.len(), 1, "rows1={:?}", row_texts(&rows1));
    assert_eq!(rows1[0].text, "a…");
}

#[test]
fn head_and_middle_ellipsize_clamp_multiline_without_surviving_newlines() {
    let (service, _) = counting_service();
    let one_line = service.shape(&paragraph(&[("a", 14.0)], 0, 0), 300.0);

    for ellipsize in [1u8, 2u8] {
        for (input, width) in [
            ("a\nb\nc", 300.0),
            (
                "very_long_first_line_that_overflows_width\nsecond_line\nthird_line",
                110.0,
            ),
            ("a\nb\n", 300.0),
        ] {
            let p = paragraph(&[(input, 14.0)], 1, ellipsize);
            let shaped = service.shape(&p, width);
            let rows = measure_lines(&service, &p, width);
            assert_eq!(
                shaped.visual_lines,
                1,
                "ellipsize={ellipsize} input={input:?} width={width} rows={:?}",
                row_texts(&rows)
            );
            assert_eq!(
                rows.len(),
                1,
                "ellipsize={ellipsize} input={input:?} width={width} rows={:?}",
                row_texts(&rows)
            );
            assert!(
                !rows[0].text.contains('\n'),
                "newline survived in {:?}",
                rows[0].text
            );
            assert!(
                rows[0].text.contains('…'),
                "expected ellipsis for ellipsize={ellipsize} input={input:?}, got {:?}",
                rows[0].text
            );
            assert!(
                !rows[0].text.contains("second_line"),
                "leaked line 2 for ellipsize={ellipsize}: {:?}",
                rows[0].text
            );
            assert!((shaped.height - one_line.height).abs() < 0.01);
        }

        // max_lines = 2 with 4 lines must produce at most 2 rows and never leak line 3.
        let p2 = paragraph(
            &[(
                "line1\nline2_long_enough_to_truncate_here\nline3\nline4",
                14.0,
            )],
            2,
            ellipsize,
        );
        let rows2 = measure_lines(&service, &p2, 110.0);
        assert_eq!(
            rows2.len(),
            2,
            "ellipsize={ellipsize} rows2={:?}",
            row_texts(&rows2)
        );
        assert_eq!(rows2[0].text, "line1");
        assert!(
            rows2[1].text.contains('…'),
            "ellipsize={ellipsize} row1={:?}",
            rows2[1].text
        );
        assert!(
            !rows2[1].text.contains("line3"),
            "leaked line3: {:?}",
            rows2[1].text
        );
    }
}

#[test]
fn unconstrained_width_clamps_multiline_in_uniform_and_mixed_flow() {
    let (service, _) = counting_service();

    // Uniform font size (wrapped_lines path)
    let uniform_one = service.shape(&paragraph(&[("a", 14.0)], 0, 0), f32::MAX);
    let uniform = paragraph(&[("a\nb\nc", 14.0)], 1, 0);
    let uniform_shaped = service.shape(&uniform, f32::MAX);
    let uniform_rows = measure_lines(&service, &uniform, f32::MAX);
    assert_eq!(
        uniform_shaped.visual_lines,
        1,
        "uniform_rows={:?}",
        row_texts(&uniform_rows)
    );
    assert_eq!(
        uniform_rows.len(),
        1,
        "uniform_rows={:?}",
        row_texts(&uniform_rows)
    );
    assert_eq!(uniform_rows[0].text, "a…");
    assert!((uniform_shaped.height - uniform_one.height).abs() < 0.01);
    assert!(
        uniform_shaped.width.is_finite() && uniform_shaped.width < 1_000.0,
        "unconstrained clamp must return finite measured width, got {}",
        uniform_shaped.width
    );

    // Mixed font sizes (flow.rs path)
    let mixed_one = service.shape(&paragraph(&[("a", 16.0), ("x", 12.0)], 0, 0), f32::MAX);
    let mixed = paragraph(&[("a", 16.0), ("\nb\nc", 12.0)], 1, 0);
    let mixed_shaped = service.shape(&mixed, f32::MAX);
    let mixed_rows = measure_lines(&service, &mixed, f32::MAX);
    assert_eq!(
        mixed_shaped.visual_lines,
        1,
        "mixed_rows={:?}",
        row_texts(&mixed_rows)
    );
    assert_eq!(
        mixed_rows.len(),
        1,
        "mixed_rows={:?}",
        row_texts(&mixed_rows)
    );
    assert_eq!(mixed_rows[0].text, "a…");
    assert!((mixed_shaped.height - mixed_one.height).abs() < 0.01);
    assert!(
        mixed_shaped.width.is_finite() && mixed_shaped.width < 1_000.0,
        "unconstrained mixed clamp must return finite measured width, got {}",
        mixed_shaped.width
    );
}

#[test]
fn multi_run_styling_stays_aligned_when_clamping_across_newlines() {
    let (service, _) = counting_service();
    let multi = ParagraphFlat {
        fragments: vec![
            TextFragmentFlat {
                text: "hel".to_string(),
                font_size: 14.0,
                font_weight: 700,
                color: 0xFFFF_0000,
                ..Default::default()
            },
            TextFragmentFlat {
                text: "lo\nwor".to_string(),
                font_size: 14.0,
                font_weight: 400,
                color: 0xFF00_FF00,
                underline: true,
                ..Default::default()
            },
            TextFragmentFlat {
                text: "ld\nend".to_string(),
                font_size: 14.0,
                font_weight: 400,
                color: 0xFF00_00FF,
                ..Default::default()
            },
        ],
        max_lines: 1,
        ellipsize: 0,
        ..Default::default()
    };

    let shaped = service.shape(&multi, 300.0);
    let rows = measure_lines(&service, &multi, 300.0);
    assert_eq!(shaped.visual_lines, 1, "rows={:?}", row_texts(&rows));
    assert_eq!(rows.len(), 1, "rows={:?}", row_texts(&rows));
    assert_eq!(rows[0].text, "hello…");

    // Check decoration/run alignment directly on the shaped WrappedLine.
    let super::line::ParagraphLine::Wrapped(ref wrapped) = shaped.lines[0] else {
        panic!("expected uniform-size WrappedLine");
    };
    assert_eq!(wrapped.line.text.as_ref(), "hello…");
    assert_eq!(wrapped.decoration_runs, 2);
    assert_eq!(wrapped.line.len(), "hello…".len());

    // Also test clamping when a narrow width cuts inside the first run.
    let narrow_rows = measure_lines(&service, &multi, 30.0);
    assert_eq!(
        narrow_rows.len(),
        1,
        "narrow_rows={:?}",
        row_texts(&narrow_rows)
    );
    assert!(narrow_rows[0].text.ends_with('…'));

    // Also test empty first line with multi-run styling.
    let empty_first = ParagraphFlat {
        fragments: vec![TextFragmentFlat {
            text: "\nsecond".to_string(),
            font_size: 14.0,
            font_weight: 400,
            color: 0xFFFF_0000,
            ..Default::default()
        }],
        max_lines: 1,
        ellipsize: 0,
        ..Default::default()
    };
    let empty_rows = measure_lines(&service, &empty_first, 300.0);
    assert_eq!(
        empty_rows.len(),
        1,
        "empty_rows={:?}",
        row_texts(&empty_rows)
    );
    assert_eq!(empty_rows[0].text, "…");
}

#[test]
fn line_clamp_never_exceeds_max_lines_across_modes_scripts_and_widths() {
    let (service, _) = counting_service();
    let samples = [
        "python3 - <<'PY'\nimport re, json\nfrom collections import Counter\n\npath = \"/home/user/...\"",
        "a\nb\nc",
        "a\nb\n",
        "\nb\nc",
        "中文段落需要换行，但不能在标点之前。\nمرحبا بالعالم שלום 😀 é\nthird",
        "first line\n\nthird line, long enough to wrap across several rows\nlast",
        "unbrokenunbrokenunbrokenunbroken",
    ];
    for text in samples {
        for max_lines in 1..=3 {
            for ellipsize in 0..=3 {
                let p = paragraph(&[(text, 14.0)], max_lines, ellipsize);
                for width in [8.0, 40.0, 60.0, 120.0, 320.0, f32::MAX] {
                    let shaped = service.shape(&p, width);
                    let rows = measure_lines(&service, &p, width);
                    assert!(
                        shaped.visual_lines <= max_lines as usize,
                        "text={text:?} max_lines={max_lines} ellipsize={ellipsize} width={width} visual_lines={} rows={:?}",
                        shaped.visual_lines,
                        row_texts(&rows)
                    );
                    assert!(
                        rows.len() <= max_lines as usize,
                        "text={text:?} max_lines={max_lines} ellipsize={ellipsize} width={width} rows={:?}",
                        row_texts(&rows)
                    );
                    assert!(
                        shaped.width.is_finite() && shaped.width < f32::MAX,
                        "non-finite width for text={text:?} width={width}: {}",
                        shaped.width
                    );
                }
            }
        }
    }
}

#[gpui::test]
fn text_service_idle_trim_shrinks_cache_after_idle_delay(cx: &mut gpui::TestAppContext) {
    let text_system = cx.update(|cx| cx.text_system().clone());
    let service = Arc::new(TextService::new(text_system));
    let _idle_task = super::spawn_idle_trim_task(
        service.clone(),
        cx.update(|cx| cx.background_executor().clone()),
    );
    let base = "The quick brown fox jumps over the lazy dog while idle trimming kicks in. ";
    for i in 0..700 {
        let body = format!("idle-trim-msg #{i}: {}", base.repeat(8));
        let p = paragraph(&[(&body, 14.0)], 0, 0);
        service.shape(&p, 280.0);
    }
    assert!(
        service.total_cached_bytes() > (4 << 20),
        "expected > 4 MiB before idle delay, got {}",
        service.total_cached_bytes()
    );

    // 10s without reaching the 15s idle window must keep caches warm.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(10));
    cx.run_until_parked();
    assert!(
        service.total_cached_bytes() > (4 << 20),
        "cache should stay warm before 15s idle window elapses"
    );

    // Activity resets the idle timer so another 10s still stays warm.
    let active = paragraph(&[("active scroll paragraph", 14.0)], 0, 0);
    service.shape(&active, 280.0);
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(10));
    cx.run_until_parked();
    assert!(
        service.total_cached_bytes() > (4 << 20),
        "recent shaping activity should defer idle trimming"
    );

    // Once 15s pass with no shaping activity, trim to <= 4 MiB and drop shapers.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(15));
    cx.run_until_parked();

    assert_eq!(
        service.shaper_count(),
        0,
        "idle trim should drop retained WindowTextSystem shapers"
    );
    assert!(
        service.total_cached_bytes() <= (4 << 20),
        "idle trim should shrink TextService to <= 4 MiB, got {}",
        service.total_cached_bytes()
    );
}

fn text_frag(text: &str, size: f32) -> TextFragmentFlat {
    TextFragmentFlat {
        text: text.to_string(),
        font_size: size,
        font_weight: 400,
        color: 0xFF00_0000,
        ..Default::default()
    }
}

fn attachment_frag(width: f32, height: f32, size: f32) -> TextFragmentFlat {
    TextFragmentFlat {
        text: "\u{FFFC}".to_string(),
        font_size: size,
        font_weight: 400,
        color: 0xFF00_0000,
        is_attachment: true,
        attachment_width: width,
        attachment_height: height,
        ..Default::default()
    }
}

#[gpui::test]
fn inline_attachment_reserves_size_and_reports_frame(cx: &mut gpui::TestAppContext) {
    cx.update(super::install_measure_handler);
    let service = super::TEXT_SERVICE.get().expect("text service installed");

    let plain = ParagraphFlat {
        fragments: vec![text_frag("before ", 14.0), text_frag(" after", 14.0)],
        ..Default::default()
    };
    let with_box = ParagraphFlat {
        fragments: vec![
            text_frag("before ", 14.0),
            attachment_frag(40.0, 20.0, 14.0),
            text_frag(" after", 14.0),
        ],
        ..Default::default()
    };

    let plain_shaped = service.shape(&plain, f32::MAX);
    let before_width = service
        .shape(
            &ParagraphFlat {
                fragments: vec![text_frag("before ", 14.0)],
                ..Default::default()
            },
            f32::MAX,
        )
        .width;
    let shaped = service.shape(&with_box, f32::MAX);

    assert_eq!(shaped.attachments.len(), 1);
    let att = shaped.attachments[0];
    assert!(!att.clipped);
    assert!((att.width - 40.0).abs() < 0.5, "width={}", att.width);
    assert!((att.height - 20.0).abs() < 0.5, "height={}", att.height);
    assert!(
        (att.x - before_width).abs() < 1.0,
        "expected attachment x near {before_width}, got {}",
        att.x
    );
    assert!(att.y >= 0.0 && att.y + att.height <= shaped.height + 0.5);
    assert!(
        (shaped.width - (plain_shaped.width + 40.0)).abs() < 1.0,
        "expected width near {}, got {}",
        plain_shaped.width + 40.0,
        shaped.width
    );
    assert!(
        shaped.height >= 20.0,
        "expected line height >= 20, got {}",
        shaped.height
    );

    // Attachment-only paragraph (e.g. a View wrapped in Text with no surrounding characters).
    let only_box = ParagraphFlat {
        fragments: vec![attachment_frag(254.0, 15.0, 13.0)],
        ..Default::default()
    };
    let only_shaped = service.shape(&only_box, f32::MAX);
    assert_eq!(only_shaped.attachments.len(), 1);
    assert!(!only_shaped.attachments[0].clipped);
    assert!((only_shaped.width - 254.0).abs() < 0.5);
    assert!((only_shaped.height - 15.0).abs() < 0.5);
    assert!((only_shaped.attachments[0].x).abs() < 0.5);
    assert!((only_shaped.attachments[0].y).abs() < 0.5);
}

#[gpui::test]
fn inline_attachment_wraps_across_lines_and_respects_text_align(cx: &mut gpui::TestAppContext) {
    cx.update(super::install_measure_handler);
    let service = super::TEXT_SERVICE.get().expect("text service installed");

    let multi = ParagraphFlat {
        fragments: vec![
            text_frag("alpha ", 14.0),
            attachment_frag(40.0, 18.0, 14.0),
            text_frag(" beta ", 14.0),
            attachment_frag(40.0, 18.0, 14.0),
            text_frag(" gamma", 14.0),
        ],
        ..Default::default()
    };
    let wrapped = service.shape(&multi, 95.0);
    assert_eq!(wrapped.attachments.len(), 2);
    assert!(!wrapped.attachments[0].clipped);
    assert!(!wrapped.attachments[1].clipped);
    assert!(
        wrapped.attachments[1].y > wrapped.attachments[0].y,
        "second attachment should wrap to a lower row: first={:?}, second={:?}",
        wrapped.attachments[0],
        wrapped.attachments[1]
    );
    assert!(wrapped.visual_lines >= 2);

    // Centered and right-aligned text shift attachments horizontally.
    let mut centered = ParagraphFlat {
        fragments: vec![text_frag("hi ", 14.0), attachment_frag(30.0, 16.0, 14.0)],
        text_align: 2,
        ..Default::default()
    };
    let center_shaped = service.shape(&centered, 300.0);
    assert_eq!(center_shaped.attachments.len(), 1);
    assert!(
        center_shaped.attachments[0].x > 100.0,
        "expected centered attachment x > 100, got {}",
        center_shaped.attachments[0].x
    );
    centered.text_align = 3;
    let right_shaped = service.shape(&centered, 300.0);
    assert!(
        (right_shaped.attachments[0].x + 30.0 - 300.0).abs() < 1.0,
        "expected right-aligned attachment to end at 300, got x={}",
        right_shaped.attachments[0].x
    );
}

#[gpui::test]
fn inline_attachment_truncation_marks_dropped_attachments_clipped(cx: &mut gpui::TestAppContext) {
    cx.update(super::install_measure_handler);
    let service = super::TEXT_SERVICE.get().expect("text service installed");

    let truncated = ParagraphFlat {
        fragments: vec![
            attachment_frag(20.0, 16.0, 14.0),
            text_frag(" Hello world ", 14.0),
            attachment_frag(40.0, 16.0, 14.0),
            text_frag(" tail", 14.0),
        ],
        max_lines: 1,
        ellipsize: 0,
        ..Default::default()
    };
    let shaped = service.shape(&truncated, 90.0);
    assert_eq!(shaped.visual_lines, 1);
    assert_eq!(shaped.attachments.len(), 2);
    assert!(!shaped.attachments[0].clipped, "first attachment fits");
    assert!((shaped.attachments[0].width - 20.0).abs() < 0.5);
    assert!(
        shaped.attachments[1].clipped,
        "second attachment was truncated past max_lines: {:?}",
        shaped.attachments[1]
    );

    // Hard newline past max_lines clips attachments on dropped lines.
    let newline_clipped = ParagraphFlat {
        fragments: vec![
            text_frag("line one\n", 14.0),
            attachment_frag(30.0, 16.0, 14.0),
        ],
        max_lines: 1,
        ellipsize: 0,
        ..Default::default()
    };
    let newline_shaped = service.shape(&newline_clipped, 300.0);
    assert_eq!(newline_shaped.attachments.len(), 1);
    assert!(newline_shaped.attachments[0].clipped);

    // Changing attachment size invalidates the paragraph cache.
    let resized = ParagraphFlat {
        fragments: vec![
            text_frag("before ", 14.0),
            attachment_frag(80.0, 20.0, 14.0),
            text_frag(" after", 14.0),
        ],
        ..Default::default()
    };
    let small = ParagraphFlat {
        fragments: vec![
            text_frag("before ", 14.0),
            attachment_frag(20.0, 20.0, 14.0),
            text_frag(" after", 14.0),
        ],
        ..Default::default()
    };
    let small_w = service.shape(&small, f32::MAX).width;
    let large_w = service.shape(&resized, f32::MAX).width;
    assert!(
        (large_w - small_w - 60.0).abs() < 1.0,
        "expected width delta 60, got small={small_w} large={large_w}"
    );
}

#[gpui::test]
fn inline_attachment_selection_and_hit_testing_follow_attachment_width(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(super::install_measure_handler);
    let p = ParagraphFlat {
        fragments: vec![
            text_frag("Hello ", 14.0),
            attachment_frag(40.0, 16.0, 14.0),
            text_frag(" world", 14.0),
        ],
        selectable: true,
        ..Default::default()
    };
    let full_text = super::paragraph_text(&p);
    let att_start = "Hello ".len();
    let att_end = att_start + "\u{FFFC}".len();
    assert_eq!(&full_text[att_start..att_end], "\u{FFFC}");

    let world_rects = super::text_range_rects(&p, 300.0, att_end..full_text.len());
    assert_eq!(world_rects.len(), 1);
    let (wx, wy, ww, wh) = world_rects[0];
    let hello_width = super::TEXT_SERVICE
        .get()
        .unwrap()
        .shape(
            &ParagraphFlat {
                fragments: vec![text_frag("Hello ", 14.0)],
                ..Default::default()
            },
            300.0,
        )
        .width;
    assert!(
        (wx - (hello_width + 40.0)).abs() < 1.0,
        "expected ' world' rect x near {}, got {wx}",
        hello_width + 40.0
    );

    let hit_world = super::text_index_at(&p, 300.0, wx + ww * 0.5, wy + wh * 0.5);
    assert!(
        hit_world.is_some_and(|ix| (att_end..=full_text.len()).contains(&ix)),
        "expected hit inside ' world' ({att_end}..={}), got {hit_world:?}",
        full_text.len()
    );
    assert_eq!(
        super::text_index_at(&p, 300.0, hello_width + 5.0, wy + wh * 0.5),
        Some(att_start)
    );
    assert_eq!(
        super::text_index_at(&p, 300.0, hello_width + 35.0, wy + wh * 0.5),
        Some(att_end)
    );

    // Copying a selection spanning an attachment omits the placeholder character.
    assert_eq!(
        super::selected_paragraph_text(&p, 0..full_text.len()).as_deref(),
        Some("Hello  world")
    );
    assert_eq!(super::selected_paragraph_text(&p, att_start..att_end), None);
}

#[gpui::test]
fn inline_attachment_adjacent_boxes_wrap_and_ellipsis_after_attachment_does_not_corrupt_it(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(super::install_measure_handler);
    let service = super::TEXT_SERVICE.get().expect("text service installed");

    // Adjacent attachments without spaces wrap cleanly onto separate rows.
    let adjacent = ParagraphFlat {
        fragments: vec![
            attachment_frag(40.0, 16.0, 14.0),
            attachment_frag(40.0, 16.0, 14.0),
        ],
        ..Default::default()
    };
    let wrapped = service.shape(&adjacent, 60.0);
    assert_eq!(wrapped.visual_lines, 2);
    assert_eq!(wrapped.attachments.len(), 2);
    assert!(!wrapped.attachments[0].clipped);
    assert!(!wrapped.attachments[1].clipped);
    assert!(wrapped.attachments[1].y > wrapped.attachments[0].y);

    // Truncating right after an attachment places the ellipsis in its own text run.
    let ellipsized = ParagraphFlat {
        fragments: vec![
            attachment_frag(40.0, 16.0, 14.0),
            text_frag("superlongwordthatwillnotfit", 14.0),
        ],
        max_lines: 1,
        ellipsize: 0,
        ..Default::default()
    };
    let cut = service.shape(&ellipsized, 60.0);
    assert_eq!(cut.visual_lines, 1);
    assert_eq!(cut.attachments.len(), 1);
    assert!(!cut.attachments[0].clipped);
    assert!((cut.attachments[0].width - 40.0).abs() < 0.5);
    let rows = measure_lines(service, &ellipsized, 60.0);
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].text.ends_with('…'),
        "expected ellipsis after kept attachment, got {:?}",
        rows[0].text
    );
}

#[gpui::test]
fn inline_attachment_tight_explicit_line_height_stays_tight_until_attachment_overflows(
    cx: &mut gpui::TestAppContext,
) {
    cx.update(super::install_measure_handler);
    let service = super::TEXT_SERVICE.get().expect("text service installed");

    // Explicit lineHeight 16 is tighter than the natural line height of 18px text.
    let mut small_icon_text = text_frag("alpha ", 18.0);
    small_icon_text.line_height = 16.0;
    let mut small_icon = attachment_frag(12.0, 12.0, 18.0);
    small_icon.line_height = 16.0;
    let mut tail = text_frag(" beta gamma delta epsilon", 18.0);
    tail.line_height = 16.0;

    let small_p = ParagraphFlat {
        fragments: vec![small_icon_text.clone(), small_icon, tail.clone()],
        ..Default::default()
    };
    let small_rows = measure_lines(service, &small_p, 110.0);
    assert!(
        small_rows.len() >= 2,
        "expected wrapped rows, got {}",
        small_rows.len()
    );
    assert!(
        (small_rows[0].height - 16.0).abs() < 0.01,
        "row with small 12x12 attachment should keep tight explicit lineHeight 16, got {} (sibling text row={})",
        small_rows[0].height,
        small_rows[1].height
    );
    assert!(
        (small_rows[0].height - small_rows[1].height).abs() < 0.01,
        "attachment row ({}) should match wrapped text-only sibling row ({})",
        small_rows[0].height,
        small_rows[1].height
    );

    // A taller 24px attachment must still expand its row while sibling text rows keep 16.
    let mut tall_box = attachment_frag(24.0, 24.0, 18.0);
    tall_box.line_height = 16.0;
    let tall_p = ParagraphFlat {
        fragments: vec![small_icon_text, tall_box, tail],
        ..Default::default()
    };
    let tall_rows = measure_lines(service, &tall_p, 110.0);
    assert!(tall_rows.len() >= 2);
    assert!(
        tall_rows[0].height > 24.0,
        "row with 24px attachment should expand past 24, got {}",
        tall_rows[0].height
    );
    assert!(
        (tall_rows[1].height - 16.0).abs() < 0.01,
        "wrapped text-only sibling row should keep explicit lineHeight 16, got {}",
        tall_rows[1].height
    );
}

#[gpui::test]
fn inline_attachment_does_not_orphan_ascii_opening_punctuation(cx: &mut gpui::TestAppContext) {
    cx.update(super::install_measure_handler);
    let service = super::TEXT_SERVICE.get().expect("text service installed");

    let p = ParagraphFlat {
        fragments: vec![
            text_frag("hello (", 14.0),
            attachment_frag(40.0, 16.0, 14.0),
            text_frag(")", 14.0),
        ],
        ..Default::default()
    };
    let hello_paren_w = service
        .shape(
            &ParagraphFlat {
                fragments: vec![text_frag("hello (", 14.0)],
                ..Default::default()
            },
            f32::MAX,
        )
        .width;
    // Wide enough for "hello (" alone, too narrow for "hello (" + 40px box.
    let rows = measure_lines(service, &p, hello_paren_w + 10.0);
    assert_eq!(rows.len(), 2, "rows={:?}", row_texts(&rows));
    assert!(
        !rows[0].text.ends_with('('),
        "opening '(' should stay attached to the inline view, got rows={:?}",
        row_texts(&rows)
    );
    assert!(
        rows[1].text.starts_with('('),
        "second row should start with '(', got rows={:?}",
        row_texts(&rows)
    );
}
