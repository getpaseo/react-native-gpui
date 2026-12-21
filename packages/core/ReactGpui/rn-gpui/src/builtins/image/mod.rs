use gpui::{prelude::*, AnyElement, App, ObjectFit, StyledImage, Window};
use serde_json::Value;

use crate::extensions::{register_component_renderer, ComponentNode, ComponentRenderer};

mod processed;

pub(crate) fn clear_processed_cache() {
    processed::clear_cache();
}

struct ImageRenderer;

impl ComponentRenderer for ImageRenderer {
    fn content(
        &self,
        node: &ComponentNode,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<AnyElement> {
        paint(&node.props, (node.frame.w, node.frame.h))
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

fn plain(uri: &str) -> Option<gpui::Img> {
    if let Some(data) = uri.strip_prefix("data:") {
        crate::node_view::decode_data_image(data).map(|image| gpui::img(std::sync::Arc::new(image)))
    } else if let Some(path) = crate::image_loader::file_uri_path(uri) {
        Some(gpui::img(path))
    } else {
        Some(gpui::img(
            crate::image_loader::dev_server_asset_url(uri).into_owned(),
        ))
    }
}

/// The image at its natural size, repeated across the box.
fn tiled(uri: String, tint: u32, blur: f32) -> AnyElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let Some(Ok(image)) = processed::image(&uri, tint, blur, window, cx) else {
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

fn paint(props: &Value, size: (f32, f32)) -> Option<AnyElement> {
    let uri = props.get("uri")?.as_str()?;
    let resize_mode = props.get("resizeMode").and_then(Value::as_str);
    let tint = props.get("tintColor").and_then(Value::as_u64).unwrap_or(0) as u32;
    let blur = props
        .get("blurRadius")
        .and_then(Value::as_f64)
        .unwrap_or(0.0) as f32;
    if resize_mode == Some("repeat") {
        return Some(tiled(uri.to_owned(), tint, blur));
    }
    let fit = fit_for(resize_mode);
    let mut image = if tint >> 24 != 0 || blur > 0.0 {
        let uri = uri.to_owned();
        gpui::img(move |window: &mut Window, cx: &mut App| {
            processed::image(&uri, tint, blur, window, cx)
        })
    } else {
        plain(uri)?
    };
    if let Some(default) = props
        .get("defaultSource")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        let mode = resize_mode.map(str::to_owned);
        image = image.with_loading(move || {
            let fit = fit_for(mode.as_deref());
            plain(&default)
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
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .bg(rgb(0xffffff))
                .children(paint(&self.0, self.1))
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
