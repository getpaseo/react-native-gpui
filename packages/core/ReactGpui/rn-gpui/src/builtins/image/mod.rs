use std::sync::Arc;

use gpui::{
    prelude::*, AnyElement, App, ImageSource, ObjectFit, RenderImage, Resource, StyledImage, Window,
};
use serde_json::Value;

use crate::extensions::{register_component_renderer, ComponentNode, ComponentRenderer};

mod cache;
mod data_uri;
mod processed;

/// What an image costs a cache. A large still image is kept encoded, so this is
/// not its pixel size.
pub(crate) fn render_image_bytes(image: &RenderImage) -> usize {
    image.memory_bytes()
}

pub(crate) fn drop_images(
    images: Vec<Arc<RenderImage>>,
    mut current_window: Option<&mut Window>,
    cx: &mut App,
) {
    for image in images {
        cx.drop_image(image, current_window.as_deref_mut());
    }
}

pub(crate) fn flush_dropped(mut current_window: Option<&mut Window>, cx: &mut App) {
    let data_dropped = data_uri::take_dropped();
    let processed_dropped = processed::take_dropped();
    drop_images(data_dropped, current_window.as_deref_mut(), cx);
    drop_images(processed_dropped, current_window, cx);
}

pub(crate) fn clear_processed_cache() {
    processed::clear_cache();
    data_uri::clear_cache();
}

pub(crate) fn on_node_removed(tag: i32, cx: &mut App) {
    data_uri::release_node(tag, None, cx);
    processed::release_node(tag);
    cache::release_node(tag, cx);
    flush_dropped(None, cx);
}

pub(crate) fn on_all_nodes_removed(cx: &mut App) {
    data_uri::release_all(cx);
    cache::clear_shared(cx);
    processed::clear_cache();
    flush_dropped(None, cx);
}

struct ImageRenderer;

impl ComponentRenderer for ImageRenderer {
    fn content(
        &self,
        node: &ComponentNode,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        paint(
            Some(node.tag),
            &node.props,
            (node.frame.w, node.frame.h),
            window,
            cx,
        )
    }

    fn render(
        &self,
        _node: &ComponentNode,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<AnyElement> {
        None
    }
}

fn fit_for(resize_mode: Option<&str>) -> ObjectFit {
    match resize_mode {
        Some("contain") => ObjectFit::Contain,
        Some("cover") => ObjectFit::Cover,
        Some("center") | Some("none") => ObjectFit::ScaleDown,
        _ => ObjectFit::Fill,
    }
}

/// What GPUI loads for a URI that is not `data:`.
fn uri_source(uri: &str) -> ImageSource {
    match crate::image_loader::file_uri_path(uri) {
        Some(path) => path.into(),
        None => crate::image_loader::dev_server_asset_url(uri)
            .into_owned()
            .into(),
    }
}

/// What the shared cache holds for `uri`; a `data:` URI has a cache of its own.
fn shared_resource(uri: &str) -> Option<Resource> {
    if uri.starts_with("data:") {
        return None;
    }
    match uri_source(uri) {
        ImageSource::Resource(resource) => Some(resource),
        _ => None,
    }
}

fn plain(
    uri: &str,
    tag: Option<i32>,
    image_cache: &gpui::Entity<cache::BoundedImageCache>,
    window: &mut Window,
    cx: &mut App,
) -> Option<gpui::Img> {
    if let Some(data) = uri.strip_prefix("data:") {
        data_uri::image_for(data, tag, window, cx).map(gpui::img)
    } else {
        if let Some(tag) = tag {
            data_uri::release_node(tag, Some(window), cx);
        }
        Some(gpui::img(uri_source(uri)).image_cache(image_cache))
    }
}

fn plain_placeholder(
    uri: &str,
    image_cache: &gpui::Entity<cache::BoundedImageCache>,
    renderer: gpui::SvgRenderer,
) -> Option<gpui::Img> {
    if let Some(data) = uri.strip_prefix("data:") {
        data_uri::image_cached(data, renderer).map(gpui::img)
    } else {
        Some(gpui::img(uri_source(uri)).image_cache(image_cache))
    }
}

/// The image at its natural size, repeated across the box.
fn tiled(uri: String, tint: u32, blur: f32, tag: Option<i32>) -> AnyElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let Some(Ok(image)) = processed::image(&uri, tint, blur, tag, window, cx) else {
                return;
            };
            let size = image.size(0);
            let scale = window.scale_factor();
            let (tile_w, tile_h) = (
                f32::from(size.width.0 as f32 / scale),
                f32::from(size.height.0 as f32 / scale),
            );
            if tile_w < 1.0 || tile_h < 1.0 {
                return;
            }
            window.with_content_mask(Some(gpui::ContentMask { bounds: bounds }), |window| {
                let mut y = 0.0;
                while y < f32::from(bounds.size.height) {
                    let mut x = 0.0;
                    while x < f32::from(bounds.size.width) {
                        let tile = gpui::Bounds {
                            origin: bounds.origin + gpui::point(gpui::px(x), gpui::px(y)),
                            size: gpui::size(gpui::px(tile_w), gpui::px(tile_h)),
                        };
                        let _ = window.paint_image(
                            tile,
                            tile,
                            gpui::Corners::default(),
                            image.clone(),
                            0,
                            false,
                        );
                        x += tile_w;
                    }
                    y += tile_h;
                }
            });
        },
    )
    .size_full()
    .into_any_element()
}

fn paint(
    tag: Option<i32>,
    props: &Value,
    size: (f32, f32),
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    flush_dropped(Some(window), cx);
    let mut shown = Vec::new();
    let element = element(tag, props, size, &mut shown, window, cx);
    if let Some(tag) = tag {
        cache::BoundedImageCache::shared(cx)
            .update(cx, |cache, cx| cache.show(tag, shown, Some(window), cx));
    }
    element
}

/// The element for `props`, adding to `shown` what it loads from the shared cache.
fn element(
    tag: Option<i32>,
    props: &Value,
    size: (f32, f32),
    shown: &mut Vec<Resource>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let uri = props.get("uri")?.as_str()?;
    let resize_mode = props.get("resizeMode").and_then(Value::as_str);
    let tint = props.get("tintColor").and_then(Value::as_u64).unwrap_or(0) as u32;
    let blur = props
        .get("blurRadius")
        .and_then(Value::as_f64)
        .unwrap_or(0.0) as f32;
    if resize_mode == Some("repeat") {
        if let Some(tag) = tag {
            data_uri::release_node(tag, Some(window), cx);
        }
        return Some(tiled(uri.to_owned(), tint, blur, tag));
    }
    let fit = fit_for(resize_mode);
    let image_cache = cache::BoundedImageCache::shared(cx);
    let mut image = if tint >> 24 != 0 || blur > 0.0 {
        if let Some(tag) = tag {
            data_uri::release_node(tag, Some(window), cx);
        }
        let uri = uri.to_owned();
        gpui::img(move |window: &mut Window, cx: &mut App| {
            processed::image(&uri, tint, blur, tag, window, cx)
        })
    } else {
        if let Some(tag) = tag {
            processed::release_node(tag);
        }
        shown.extend(shared_resource(uri));
        plain(uri, tag, &image_cache, window, cx)?
    };
    if let Some(default) = props
        .get("defaultSource")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        shown.extend(shared_resource(&default));
        let mode = resize_mode.map(str::to_owned);
        let placeholder_cache = image_cache.clone();
        let renderer = cx.svg_renderer();
        image = image.with_loading(move || {
            let fit = fit_for(mode.as_deref());
            plain_placeholder(&default, &placeholder_cache, renderer.clone())
                .map(|placeholder| placeholder.size_full().object_fit(fit).into_any_element())
                .unwrap_or_else(|| gpui::Empty.into_any_element())
        });
    }
    // The node's size in points, not 100%: the decoder reads it before the
    // image has loaded to know how big a picture to make. The box has its
    // own ratio; without one gpui gives the element the picture's, and layout
    // then grows a box that is wider than the picture to match it, so
    // `contain` has nothing left to pillarbox.
    let image = if size.0 > 0.0 && size.1 > 0.0 {
        image
            .w(gpui::px(size.0))
            .h(gpui::px(size.1))
            .aspect_ratio(size.0 / size.1)
    } else {
        image.size_full()
    };
    Some(image.object_fit(fit).into_any_element())
}

pub fn register() {
    register_component_renderer("Image", std::sync::Arc::new(ImageRenderer));
}

#[cfg(all(test, feature = "visual-capture", not(windows)))]
mod tests {
    use super::paint;
    use base64::Engine;
    use gpui::{div, prelude::*, px, rgb, TestAppContext, Window};
    use serde_json::json;

    struct Frame(serde_json::Value, (f32, f32));

    impl Render for Frame {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
                .size_full()
                .bg(rgb(0xffffff))
                .children(paint(None, &self.0, self.1, window, cx))
        }
    }

    fn solid_png(width: u32, height: u32) -> String {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(width, height, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
        )
    }

    /// The `(left, top, right, bottom)` pixels, in the box's own coordinates, that
    /// a `width`x`height` image painted red inside a `box_size` box with `mode`.
    fn painted(
        cx: &mut TestAppContext,
        mode: &str,
        (width, height): (u32, u32),
        box_size: (f32, f32),
    ) -> (u32, u32, u32, u32) {
        cx.enable_rendering(gpui_platform::cpu_test_rendering());
        let props = json!({ "uri": solid_png(width, height), "resizeMode": mode });
        let window = cx.add_window(|_, _| Frame(props, box_size));
        let scene = gpui::size(px(box_size.0 + 20.0), px(box_size.1 + 20.0));
        for _ in 0..3 {
            cx.update_window(window.into(), |_, window, cx| {
                window.resize(scene);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        let rendered = cx
            .update_window(window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .unwrap()
            .expect("test rendering");
        let scale = rendered.width() as f32 / f32::from(scene.width);
        let to_points = |pixels: u32| (pixels as f32 / scale).round() as u32;
        rendered
            .enumerate_pixels()
            .filter(|(_, _, p)| p[0] > 200 && p[1] < 60 && p[2] < 60)
            .fold(None, |found, (x, y, _)| {
                let (l, t, r, b) = found.unwrap_or((x, y, x, y));
                Some((l.min(x), t.min(y), r.max(x), b.max(y)))
            })
            .map(|(l, t, r, b)| {
                (
                    to_points(l),
                    to_points(t),
                    to_points(r + 1),
                    to_points(b + 1),
                )
            })
            .expect("no image painted")
    }

    fn assert_box(actual: (u32, u32, u32, u32), expected: (u32, u32, u32, u32)) {
        let close = |a: u32, b: u32| a.abs_diff(b) <= 1;
        assert!(
            close(actual.0, expected.0)
                && close(actual.1, expected.1)
                && close(actual.2, expected.2)
                && close(actual.3, expected.3),
            "painted {actual:?}, expected {expected:?}"
        );
    }

    #[gpui::test]
    fn contain_pillarboxes_a_wide_box(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "contain", (40, 20), (320.0, 40.0)),
            (120, 0, 200, 40),
        );
    }

    #[gpui::test]
    fn contain_pillarboxes_a_short_wide_box(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "contain", (40, 20), (200.0, 60.0)),
            (40, 0, 160, 60),
        );
    }

    #[gpui::test]
    fn contain_pillarboxes_a_portrait_image(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "contain", (20, 40), (200.0, 100.0)),
            (75, 0, 125, 100),
        );
    }

    #[gpui::test]
    fn contain_letterboxes_a_tall_box(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "contain", (40, 20), (60.0, 60.0)),
            (0, 15, 60, 45),
        );
    }

    #[gpui::test]
    fn contain_fills_a_box_of_the_same_ratio(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "contain", (40, 20), (100.0, 50.0)),
            (0, 0, 100, 50),
        );
    }

    #[gpui::test]
    fn cover_fills_the_box(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "cover", (40, 20), (200.0, 60.0)),
            (0, 0, 200, 60),
        );
    }

    #[gpui::test]
    fn stretch_fills_the_box(cx: &mut TestAppContext) {
        assert_box(
            painted(cx, "stretch", (40, 20), (60.0, 60.0)),
            (0, 0, 60, 60),
        );
    }
}

#[cfg(all(test, feature = "visual-capture"))]
mod atlas_leak_tests {
    use super::paint;
    use base64::Engine;
    use gpui::{div, prelude::*, px, ImageSource, Resource, TestAppContext, Window};
    use serde_json::json;

    struct ImageFrame(serde_json::Value);

    impl Render for ImageFrame {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
                .size_full()
                .children(paint(Some(1), &self.0, (40.0, 40.0), window, cx))
        }
    }

    fn png_bytes(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(width, height, image::Rgba(color))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[gpui::test]
    fn data_uri_image_does_not_leak_into_unbounded_asset_cache(cx: &mut TestAppContext) {
        let raw = png_bytes(16, 16, [255, 0, 0, 255]);
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&raw)
        );
        let probe_image = std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, raw));
        let props = json!({ "uri": uri, "resizeMode": "cover" });
        let window = cx.add_window(|_, _| ImageFrame(props));
        let scene = gpui::size(px(80.0), px(80.0));
        for _ in 0..3 {
            cx.update_window(window.into(), |_, window, cx| {
                window.resize(scene);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        let leaked_into_global_assets = cx.update(|cx| probe_image.is_asset_cached(cx));
        assert!(
            !leaked_into_global_assets,
            "data: URI image must use our bounded cache instead of leaking into unbounded App::assets"
        );
    }

    #[gpui::test]
    fn file_uri_image_uses_bounded_image_cache_instead_of_unbounded_asset_cache(
        cx: &mut TestAppContext,
    ) {
        let path = std::env::temp_dir().join(format!(
            "rn-gpui-bounded-cache-test-{}.png",
            std::process::id()
        ));
        std::fs::write(&path, png_bytes(16, 16, [0, 255, 0, 255])).unwrap();
        let uri = gpui::http_client::Url::from_file_path(&path)
            .unwrap()
            .to_string();
        let props = json!({ "uri": uri, "resizeMode": "cover" });
        let window = cx.add_window(|_, _| ImageFrame(props));
        let scene = gpui::size(px(80.0), px(80.0));
        for _ in 0..3 {
            cx.update_window(window.into(), |_, window, cx| {
                window.resize(scene);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.run_until_parked();
        }
        let source = ImageSource::Resource(Resource::Path(path.clone().into()));
        let leaked_into_global_assets = cx.update(|cx| source.is_asset_cached(cx));
        let _ = std::fs::remove_file(&path);
        assert!(
            !leaked_into_global_assets,
            "file:// Image must use the shared bounded gpui::ImageCache instead of unbounded Window::asset_cache"
        );
    }

    #[gpui::test]
    fn data_uri_image_reuses_image_id_across_paints(cx: &mut TestAppContext) {
        let raw = png_bytes(16, 16, [0, 0, 255, 255]);
        let payload = format!(
            "image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&raw)
        );
        let uri = format!("data:{payload}");
        let props = json!({ "uri": uri, "resizeMode": "cover" });
        let window = cx.add_window(|_, _| ImageFrame(props));
        let scene = gpui::size(px(80.0), px(80.0));
        cx.update_window(window.into(), |_, window, cx| {
            window.resize(scene);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let (first_id, second_id) = cx
            .update_window(window.into(), |_, window, cx| {
                let first = super::data_uri::image_for(&payload, Some(900_001), window, cx)
                    .expect("data URI cached on first lookup");
                let second = super::data_uri::image_for(&payload, Some(900_001), window, cx)
                    .expect("data URI cached on second lookup");
                (first.id, second.id)
            })
            .unwrap();
        assert_eq!(
            first_id, second_id,
            "repeatedly painting the same data: URI must reuse the exact same ImageId"
        );

        let mut probe =
            gpui::RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
        probe.id = first_id;
        let in_atlas = cx
            .update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap();
        assert!(
            in_atlas,
            "painted data: URI image should be in sprite atlas"
        );
        cx.update(|cx| super::on_node_removed(900_001, cx));
    }

    /// One `<Image>` per `(tag, uri)` pair, as mounted nodes.
    struct ImageNodes(Vec<(i32, String)>);

    impl Render for ImageNodes {
        fn render(
            &mut self,
            window: &mut Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let images: Vec<_> = self
                .0
                .iter()
                .filter_map(|(tag, uri)| {
                    paint(Some(*tag), &json!({ "uri": uri }), (32.0, 32.0), window, cx)
                })
                .collect();
            div().size_full().children(images)
        }
    }

    #[gpui::test]
    fn mounted_images_stay_cached_past_the_budget_until_released(cx: &mut TestAppContext) {
        // Each 64x64 RGBA image is 16,384 B; a 20,000 B budget holds one.
        const BUDGET: usize = 20_000;
        const IMAGE: usize = 64 * 64 * 4;
        let cache = cx.update(|cx| super::cache::BoundedImageCache::install_shared(BUDGET, 16, cx));
        let paths: Vec<std::path::PathBuf> = (0..4u8)
            .map(|index| {
                let path = std::env::temp_dir()
                    .join(format!("rn-gpui-pinned-{}-{index}.png", std::process::id()));
                std::fs::write(&path, png_bytes(64, 64, [index * 60, 0, 0, 255])).unwrap();
                path
            })
            .collect();
        let uri = |index: usize| {
            gpui::http_client::Url::from_file_path(&paths[index])
                .unwrap()
                .to_string()
        };
        let window =
            cx.add_window(|_, _| ImageNodes(vec![(11, uri(0)), (12, uri(1)), (13, uri(2))]));
        let redraw = |cx: &mut TestAppContext| {
            for _ in 0..3 {
                window.update(cx, |_, _, cx| cx.notify()).unwrap();
                cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap();
                super::cache::settle(cx);
            }
        };
        let ids = |cx: &mut TestAppContext| {
            cache.read_with(cx, |cache, _| {
                paths
                    .iter()
                    .map(|path| cache.image_id(&Resource::Path(path.clone().into())))
                    .collect::<Vec<_>>()
            })
        };
        let in_atlas = |cx: &mut TestAppContext, id: gpui::ImageId| {
            let mut probe =
                gpui::RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
            probe.id = id;
            cx.update_window(window.into(), |_, window, _| {
                window.has_image_atlas_entry(&probe)
            })
            .unwrap()
        };
        let total = |cx: &mut TestAppContext| cache.read_with(cx, |cache, _| cache.total_bytes());

        redraw(cx);
        let mounted = ids(cx);
        assert!(mounted[..3].iter().all(Option::is_some), "{mounted:?}");
        redraw(cx);
        assert_eq!(
            ids(cx),
            mounted,
            "a mounted image was evicted and loaded again"
        );
        assert_eq!(total(cx), 3 * IMAGE);

        // A node that changes source lets go of the old one.
        window
            .update(cx, |view, _, _| view.0[0].1 = uri(3))
            .unwrap();
        redraw(cx);
        let changed = ids(cx);
        assert_eq!(changed[0], None, "the replaced source is still cached");
        assert_eq!(changed[1..3], mounted[1..3]);
        assert!(changed[3].is_some());
        assert!(!in_atlas(cx, mounted[0].unwrap()));
        assert!(in_atlas(cx, changed[1].unwrap()));

        // Unmounting reclaims without waiting for another image to load.
        window.update(cx, |view, _, _| view.0.clear()).unwrap();
        for tag in [11, 12, 13] {
            cx.update(|cx| super::on_node_removed(tag, cx));
        }
        assert!(total(cx) <= BUDGET, "{} B still cached", total(cx));
        let remaining = ids(cx);
        for (before, after) in changed.iter().zip(&remaining) {
            if let (Some(id), None) = (before, after) {
                assert!(!in_atlas(cx, *id), "evicted image left in the atlas");
            }
        }
        assert_eq!(remaining.iter().flatten().count(), 1);

        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
    }
}
