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

    async fn set_image_from_uri(&self, uri: String) -> Result<(), ModuleError> {
        let (executor, client) =
            on_main(|cx| (cx.background_executor().clone(), cx.http_client())).await?;
        let normalized = executor
            .spawn(async move {
                let bytes = crate::image_loader::load_bytes(&uri, client).await?;
                image::normalize_image_bytes_to_png(&bytes)
            })
            .await
            .map_err(ModuleError::new)?;
        on_main(move |cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_image(&normalized));
        })
        .await
    }

    async fn save_image_from_uri(
        &self,
        uri: String,
        suggested_name: Option<String>,
    ) -> Result<Option<String>, ModuleError> {
        let (executor, client) =
            on_main(|cx| (cx.background_executor().clone(), cx.http_client())).await?;
        let bytes = executor
            .spawn(async move { crate::image_loader::load_bytes(&uri, client).await })
            .await
            .map_err(ModuleError::new)?;
        let sanitized_name = image::sanitize_suggested_name(suggested_name.as_deref(), &bytes);
        let directory = image::default_save_directory();
        let receiver =
            on_main(move |cx| cx.prompt_for_new_path(&directory, Some(&sanitized_name))).await?;
        let Some(dest_path) = receiver
            .await
            .map_err(|_| ModuleError::new("the save dialog was closed"))?
            .map_err(|error| ModuleError::new(error.to_string()))?
        else {
            return Ok(None);
        };
        let saved_path = executor
            .spawn(async move {
                image::write_file_atomic(&dest_path, &bytes)?;
                Ok::<String, String>(dest_path.to_string_lossy().into_owned())
            })
            .await
            .map_err(ModuleError::new)?;
        Ok(Some(saved_path))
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

    /// Inserts a minimal EXIF APP1 segment with Orientation = 6 (90° CW) into a JPEG.
    fn inject_exif_rotate_90(jpeg: &[u8]) -> Vec<u8> {
        assert!(jpeg.len() >= 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);
        // Little-endian TIFF header + 1 IFD0 entry (tag 0x0112 Orientation = SHORT 1 = 6).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II"); // little-endian
        tiff.extend_from_slice(&42u16.to_le_bytes()); // TIFF magic
        tiff.extend_from_slice(&8u32.to_le_bytes()); // offset to IFD0
        tiff.extend_from_slice(&1u16.to_le_bytes()); // entry count
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes()); // count
        tiff.extend_from_slice(&6u16.to_le_bytes()); // Rotate90
        tiff.extend_from_slice(&0u16.to_le_bytes()); // padding
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0

        let mut payload = Vec::new();
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&tiff);
        let seg_len = (payload.len() + 2) as u16;

        let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
        out.extend_from_slice(&jpeg[..2]); // SOI
        out.extend_from_slice(&[0xFF, 0xE1]); // APP1
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[gpui::test]
    fn set_image_from_uri_normalizes_data_uri_file_uri_webp_gif_and_exif_jpeg(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "rn-gpui-clip-uri-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let (executor, client) =
            cx.update(|app| (app.background_executor().clone(), app.http_client()));

        // 1. data:image/png;base64,... -> valid PNG with matching dimensions.
        let png = encode_rgba_fixture(3, 2, ::image::ImageFormat::Png);
        let data_uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
        let from_data = futures::executor::block_on(async {
            let bytes = crate::image_loader::load_bytes(&data_uri, client.clone())
                .await
                .expect("data URI should load");
            clip_img::normalize_image_bytes_to_png(&bytes).expect("PNG should normalize")
        });
        assert_eq!(from_data.format, gpui::ImageFormat::Png);
        let decoded = ::image::load_from_memory(&from_data.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (3, 2));

        // 2. file:// URI -> valid PNG written to clipboard.
        let file_path = dir.join("sample.png");
        std::fs::write(&file_path, &png).unwrap();
        let file_uri = clip_img::path_to_file_uri(&file_path);
        let from_file = futures::executor::block_on(async {
            let bytes = crate::image_loader::load_bytes(&file_uri, client.clone())
                .await
                .expect("file URI should load");
            clip_img::normalize_image_bytes_to_png(&bytes).expect("file PNG should normalize")
        });
        cx.update(|app| {
            app.write_to_clipboard(gpui::ClipboardItem::new_image(&from_file));
            let read_back =
                clip_img::read_clipboard_image(app.read_from_clipboard().as_ref(), None)
                    .unwrap()
                    .expect("clipboard should contain normalized PNG");
            assert_eq!(read_back.mime_type, "image/png");
            assert_eq!((read_back.width, read_back.height), (3.0, 2.0));
        });

        // 3. EXIF-rotated 2x4 JPEG (Orientation::Rotate90) -> 4x2 PNG.
        // Paint top-left pixel (0, 0) bright red; after 90° CW it lands at (3, 0).
        let mut raw_rgb = ::image::RgbImage::from_pixel(2, 4, ::image::Rgb([0, 0, 255]));
        raw_rgb.put_pixel(0, 0, ::image::Rgb([255, 0, 0]));
        let mut jpeg_bytes = Vec::new();
        ::image::DynamicImage::ImageRgb8(raw_rgb)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg_bytes),
                ::image::ImageFormat::Jpeg,
            )
            .unwrap();
        let rotated_jpeg = inject_exif_rotate_90(&jpeg_bytes);
        let from_exif =
            clip_img::normalize_image_bytes_to_png(&rotated_jpeg).expect("EXIF JPEG should decode");
        assert_eq!(from_exif.format, gpui::ImageFormat::Png);
        assert_eq!(
            ::image::guess_format(&from_exif.bytes).unwrap(),
            ::image::ImageFormat::Png
        );
        let rotated_png = ::image::load_from_memory(&from_exif.bytes)
            .unwrap()
            .to_rgb8();
        assert_eq!((rotated_png.width(), rotated_png.height()), (4, 2));
        let top_right = rotated_png.get_pixel(3, 0);
        let top_left = rotated_png.get_pixel(0, 0);
        assert!(
            top_right[0] > 180 && top_right[2] < 80,
            "expected rotated red pixel at (3, 0), got {top_right:?}"
        );
        assert!(
            top_left[2] > 180 && top_left[0] < 80,
            "expected blue pixel at (0, 0), got {top_left:?}"
        );

        // 4. WebP -> PNG normalization.
        let webp = encode_rgba_fixture(5, 3, ::image::ImageFormat::WebP);
        let from_webp = clip_img::normalize_image_bytes_to_png(&webp).expect("WebP should decode");
        assert_eq!(from_webp.format, gpui::ImageFormat::Png);
        assert_eq!(
            ::image::guess_format(&from_webp.bytes).unwrap(),
            ::image::ImageFormat::Png
        );
        let decoded_webp = ::image::load_from_memory(&from_webp.bytes).unwrap();
        assert_eq!((decoded_webp.width(), decoded_webp.height()), (5, 3));

        // 5. GIF -> PNG normalization (first frame).
        let gif = encode_rgba_fixture(4, 2, ::image::ImageFormat::Gif);
        let from_gif = clip_img::normalize_image_bytes_to_png(&gif).expect("GIF should decode");
        assert_eq!(from_gif.format, gpui::ImageFormat::Png);
        let decoded_gif = ::image::load_from_memory(&from_gif.bytes).unwrap();
        assert_eq!((decoded_gif.width(), decoded_gif.height()), (4, 2));

        // 6. Vector XML and corrupt bytes return clean descriptive errors.
        let vector_err = clip_img::normalize_image_bytes_to_png(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"></svg>"#,
        )
        .expect_err("vector image should return an error");
        assert!(
            vector_err.to_ascii_lowercase().contains("svg"),
            "expected vector format error message, got {vector_err}"
        );
        assert!(clip_img::normalize_image_bytes_to_png(b"not an image").is_err());

        // 7. Missing file URI returns a clean error.
        let missing_uri = clip_img::path_to_file_uri(&dir.join("does-not-exist.png"));
        let missing_task = executor
            .spawn(async move { crate::image_loader::load_bytes(&missing_uri, client).await });
        cx.run_until_parked();
        assert!(futures::executor::block_on(missing_task).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_suggested_name_handles_traversal_empty_control_chars_and_extensions() {
        let png = encode_rgba_fixture(2, 2, ::image::ImageFormat::Png);
        let jpeg = encode_rgba_fixture(2, 2, ::image::ImageFormat::Jpeg);
        let webp = encode_rgba_fixture(2, 2, ::image::ImageFormat::WebP);
        let vector = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"></svg>"#;

        assert_eq!(
            clip_img::sanitize_suggested_name(Some("../../foo/bar.png"), &png),
            "bar.png"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some(r"..\..\win\dir\shot.webp"), &webp),
            "shot.webp"
        );
        assert_eq!(clip_img::sanitize_suggested_name(None, &png), "image.png");
        assert_eq!(
            clip_img::sanitize_suggested_name(Some(""), &png),
            "image.png"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("   "), &jpeg),
            "image.jpg"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("../.."), &png),
            "image.png"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("."), &png),
            "image.png"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("photo"), &jpeg),
            "photo.jpg"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("photo."), &jpeg),
            "photo.jpg"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("photo.png"), &jpeg),
            "photo.png"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("a\0b\nc.png"), &png),
            "abc.png"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("vector"), vector),
            "vector.svg"
        );
        assert_eq!(
            clip_img::sanitize_suggested_name(Some("../../.png"), &png),
            "image.png"
        );
    }

    #[test]
    fn write_file_atomic_preserves_exact_bytes_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "rn-gpui-save-atomic-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let original_jpeg = encode_rgba_fixture(4, 3, ::image::ImageFormat::Jpeg);
        let dest = dir.join("saved.jpg");
        clip_img::write_file_atomic(&dest, &original_jpeg).expect("atomic write should succeed");
        assert_eq!(std::fs::read(&dest).unwrap(), original_jpeg);

        // Overwrite existing file cleanly.
        let replacement = encode_rgba_fixture(2, 2, ::image::ImageFormat::Png);
        clip_img::write_file_atomic(&dest, &replacement).expect("atomic overwrite should succeed");
        assert_eq!(std::fs::read(&dest).unwrap(), replacement);

        // No leftover temp files in destination directory.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["saved.jpg".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
