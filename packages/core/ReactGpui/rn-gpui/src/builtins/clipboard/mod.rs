pub(crate) mod image;

use rn_gpui_module::{ModuleError, ModuleThread};

use crate::builtins::main_thread::on_main;
use crate::builtins::rn_gpui_specs::{
    ClipboardImage, GetConstantsResult, GetImageFormat, NativeGpuiClipboardEvents,
    NativeGpuiClipboardSpec,
};

struct ClipboardModule;

impl NativeGpuiClipboardSpec for ClipboardModule {
    const THREAD: ModuleThread = ModuleThread::Main;

    fn new(_events: NativeGpuiClipboardEvents) -> Self {
        Self
    }

    fn get_constants(&self) -> Result<GetConstantsResult, ModuleError> {
        Ok(GetConstantsResult {})
    }

    async fn get_string(&self) -> Result<String, ModuleError> {
        on_main(|cx| {
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap_or_default()
        })
        .await
    }

    fn set_string(&self, content: String) {
        crate::desktop::post_to_main(Box::new(move |cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(content));
        }));
    }

    async fn has_image(&self) -> Result<bool, ModuleError> {
        on_main(|cx| image::has_image(cx.read_from_clipboard().as_ref())).await
    }

    async fn get_image(
        &self,
        format: Option<GetImageFormat>,
    ) -> Result<Option<ClipboardImage>, ModuleError> {
        on_main(move |cx| image::read_clipboard_image(cx.read_from_clipboard().as_ref(), format))
            .await?
            .map_err(ModuleError::new)
    }

    async fn set_image(&self, base64_image: String) -> Result<(), ModuleError> {
        let decoded = image::decode_base64_image(&base64_image).map_err(ModuleError::new)?;
        on_main(move |cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_image(&decoded));
        })
        .await
    }
}

pub fn register() {
    rn_gpui_module::register(
        crate::builtins::rn_gpui_specs::native_gpui_clipboard_module::<ClipboardModule>(),
    );
}

#[cfg(test)]
mod tests {
    use super::image as clip_img;
    use crate::builtins::rn_gpui_specs::GetImageFormat;
    use base64::Engine as _;

    fn encode_rgba_fixture(width: u32, height: u32, format: ::image::ImageFormat) -> Vec<u8> {
        let img = ::image::RgbaImage::from_fn(width, height, |x, y| {
            ::image::Rgba([(x * 50) as u8, (y * 70) as u8, 128, 200])
        });
        let dyn_img = if format == ::image::ImageFormat::Jpeg {
            ::image::DynamicImage::ImageRgb8(::image::DynamicImage::ImageRgba8(img).to_rgb8())
        } else {
            ::image::DynamicImage::ImageRgba8(img)
        };
        let mut bytes = Vec::new();
        dyn_img
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode fixture");
        bytes
    }

    #[gpui::test]
    fn has_image_and_get_image_handle_empty_and_text_clipboards(cx: &mut gpui::TestAppContext) {
        cx.update(|app| {
            assert!(!clip_img::has_image(app.read_from_clipboard().as_ref()));
            assert_eq!(
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None).unwrap(),
                None
            );

            app.write_to_clipboard(gpui::ClipboardItem::new_string("plain text".into()));
            assert!(!clip_img::has_image(app.read_from_clipboard().as_ref()));
            assert_eq!(
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None).unwrap(),
                None
            );
        });
    }

    #[gpui::test]
    fn get_image_preserves_png_and_transcodes_non_png_and_jpeg(cx: &mut gpui::TestAppContext) {
        let png = encode_rgba_fixture(6, 4, ::image::ImageFormat::Png);
        let tiff = encode_rgba_fixture(5, 3, ::image::ImageFormat::Tiff);

        cx.update(|app| {
            // PNG -> default PNG preserves original bytes verbatim.
            let png_item = gpui::ClipboardItem::new_image(&gpui::Image {
                format: gpui::ImageFormat::Png,
                id: gpui::hash(&png),
                bytes: png.clone(),
            });
            app.write_to_clipboard(png_item);
            assert!(clip_img::has_image(app.read_from_clipboard().as_ref()));
            let out_png = clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None)
                .unwrap()
                .expect("expected PNG clipboard image");
            assert_eq!(out_png.mime_type, "image/png");
            assert_eq!(out_png.width, 6.0);
            assert_eq!(out_png.height, 4.0);
            let decoded_png = base64::engine::general_purpose::STANDARD
                .decode(&out_png.data)
                .unwrap();
            assert_eq!(decoded_png, png);

            // RGBA PNG -> JPEG transcodes cleanly without alpha failure.
            let out_jpeg = clip_img::read_clipboard_image(
                app.read_from_clipboard().as_ref(),
                Some(GetImageFormat::Jpeg),
            )
            .unwrap()
            .expect("expected JPEG clipboard image");
            assert_eq!(out_jpeg.mime_type, "image/jpeg");
            assert_eq!(out_jpeg.width, 6.0);
            assert_eq!(out_jpeg.height, 4.0);
            let decoded_jpeg = base64::engine::general_purpose::STANDARD
                .decode(&out_jpeg.data)
                .unwrap();
            assert_eq!(
                ::image::guess_format(&decoded_jpeg).unwrap(),
                ::image::ImageFormat::Jpeg
            );

            // TIFF -> default PNG transcodes to PNG with matching dimensions.
            let tiff_item = gpui::ClipboardItem::new_image(&gpui::Image {
                format: gpui::ImageFormat::Tiff,
                id: gpui::hash(&tiff),
                bytes: tiff.clone(),
            });
            app.write_to_clipboard(tiff_item);
            assert!(clip_img::has_image(app.read_from_clipboard().as_ref()));
            let from_tiff =
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None)
                    .unwrap()
                    .expect("expected PNG transcoded from TIFF");
            assert_eq!(from_tiff.mime_type, "image/png");
            assert_eq!(from_tiff.width, 5.0);
            assert_eq!(from_tiff.height, 3.0);
            let decoded_from_tiff = base64::engine::general_purpose::STANDARD
                .decode(&from_tiff.data)
                .unwrap();
            assert_eq!(
                ::image::guess_format(&decoded_from_tiff).unwrap(),
                ::image::ImageFormat::Png
            );
        });
    }

    #[gpui::test]
    fn set_image_round_trips_raw_base64_and_data_uri(cx: &mut gpui::TestAppContext) {
        let png = encode_rgba_fixture(3, 2, ::image::ImageFormat::Png);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let data_uri = format!("data:image/png;base64,{b64}");

        let img_raw = clip_img::decode_base64_image(&b64).expect("raw base64 should decode");
        let img_uri = clip_img::decode_base64_image(&data_uri).expect("data URI should decode");
        assert_eq!(img_raw.format, gpui::ImageFormat::Png);
        assert_eq!(img_raw.bytes, png);
        assert_eq!(img_uri.bytes, png);

        cx.update(|app| {
            app.write_to_clipboard(gpui::ClipboardItem::new_image(&img_uri));
            assert!(clip_img::has_image(app.read_from_clipboard().as_ref()));
            let read_back =
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None)
                    .unwrap()
                    .unwrap();
            assert_eq!(read_back.width, 3.0);
            assert_eq!(read_back.height, 2.0);
        });

        assert!(clip_img::decode_base64_image("not-valid-base64!!!").is_err());
        assert!(clip_img::decode_base64_image("data:image/png,plain").is_err());
        assert!(clip_img::decode_base64_image("").is_err());
    }

    #[test]
    fn path_to_file_uri_handles_unix_windows_and_spaces() {
        assert_eq!(
            clip_img::path_to_file_uri(std::path::Path::new("/tmp/my folder/a#1.png")),
            "file:///tmp/my%20folder/a%231.png"
        );
        assert_eq!(
            clip_img::path_to_file_uri(std::path::Path::new(r"C:\Users\Jane Doe\clip.png")),
            "file:///C:/Users/Jane%20Doe/clip.png"
        );
    }

    #[gpui::test]
    fn has_image_and_get_image_support_external_image_files(cx: &mut gpui::TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "rn-gpui-clip-ext-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let png = encode_rgba_fixture(6, 4, ::image::ImageFormat::Png);
        let tiff = encode_rgba_fixture(5, 3, ::image::ImageFormat::Tiff);
        let png_path = dir.join("Screenshot 2026-12-22 at 19.32.24.png");
        let tiff_path = dir.join("capture.tiff");
        let txt_path = dir.join("notes.txt");
        std::fs::write(&png_path, &png).unwrap();
        std::fs::write(&tiff_path, &tiff).unwrap();
        std::fs::write(&txt_path, b"plain text file").unwrap();

        cx.update(|app| {
            // Finder-style PNG external path + companion filename string.
            app.write_to_clipboard(gpui::ClipboardItem {
                entries: vec![
                    gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                        vec![png_path.clone()].into(),
                    )),
                    gpui::ClipboardEntry::String(gpui::ClipboardString::new(
                        "Screenshot 2026-12-22 at 19.32.24".to_string(),
                    )),
                ],
            });
            assert!(clip_img::has_image(app.read_from_clipboard().as_ref()));
            let out_png = clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None)
                .unwrap()
                .expect("expected PNG from external path");
            assert_eq!(out_png.mime_type, "image/png");
            assert_eq!(out_png.width, 6.0);
            assert_eq!(out_png.height, 4.0);
            let decoded_png = base64::engine::general_purpose::STANDARD
                .decode(&out_png.data)
                .unwrap();
            assert_eq!(decoded_png, png);

            let out_jpeg = clip_img::read_clipboard_image(
                app.read_from_clipboard().as_ref(),
                Some(GetImageFormat::Jpeg),
            )
            .unwrap()
            .expect("expected JPEG transcoded from external PNG");
            assert_eq!(out_jpeg.mime_type, "image/jpeg");
            assert_eq!(out_jpeg.width, 6.0);
            assert_eq!(out_jpeg.height, 4.0);

            // Finder-copied TIFF file -> transcoded to PNG.
            app.write_to_clipboard(gpui::ClipboardItem {
                entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    vec![tiff_path.clone()].into(),
                ))],
            });
            assert!(clip_img::has_image(app.read_from_clipboard().as_ref()));
            let from_tiff =
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None)
                    .unwrap()
                    .expect("expected PNG transcoded from external TIFF");
            assert_eq!(from_tiff.mime_type, "image/png");
            assert_eq!(from_tiff.width, 5.0);
            assert_eq!(from_tiff.height, 3.0);

            // Non-image external file (.txt) -> not an image.
            app.write_to_clipboard(gpui::ClipboardItem {
                entries: vec![
                    gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                        vec![txt_path.clone()].into(),
                    )),
                    gpui::ClipboardEntry::String(gpui::ClipboardString::new(
                        "notes.txt".to_string(),
                    )),
                ],
            });
            assert!(!clip_img::has_image(app.read_from_clipboard().as_ref()));
            assert_eq!(
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None).unwrap(),
                None
            );

            // Directory / non-existent path -> not an image.
            app.write_to_clipboard(gpui::ClipboardItem {
                entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    vec![dir.clone(), dir.join("missing.png")].into(),
                ))],
            });
            assert!(!clip_img::has_image(app.read_from_clipboard().as_ref()));
            assert_eq!(
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None).unwrap(),
                None
            );

            // Oversized image file exceeding the safety cap -> skipped without OOM.
            let huge_path = dir.join("huge.png");
            {
                let mut huge = std::fs::File::create(&huge_path).unwrap();
                std::io::Write::write_all(&mut huge, &png).unwrap();
                huge.set_len(clip_img::MAX_CLIPBOARD_IMAGE_FILE_BYTES + 1)
                    .unwrap();
            }
            app.write_to_clipboard(gpui::ClipboardItem {
                entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    vec![huge_path].into(),
                ))],
            });
            assert!(!clip_img::has_image(app.read_from_clipboard().as_ref()));
            assert_eq!(
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None).unwrap(),
                None
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }
}
