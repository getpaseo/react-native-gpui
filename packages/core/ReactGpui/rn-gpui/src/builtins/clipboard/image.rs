use base64::Engine as _;
use image::GenericImageView as _;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::builtins::rn_gpui_specs::{ClipboardImage, GetImageFormat};

static PASTED_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EncodedClipboardImage {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mime_type: &'static str,
    pub(crate) extension: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MaterializedClipboardFile {
    pub(crate) uri: String,
    pub(crate) mime_type: &'static str,
    pub(crate) file_name: String,
    pub(crate) file_size: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

pub(crate) fn first_image(item: &gpui::ClipboardItem) -> Option<&gpui::Image> {
    item.entries().iter().find_map(|entry| match entry {
        gpui::ClipboardEntry::Image(image) => Some(image),
        _ => None,
    })
}

pub(crate) fn has_image(item: Option<&gpui::ClipboardItem>) -> bool {
    item.and_then(first_image).is_some()
}

pub(crate) fn has_pasteable_content(item: Option<&gpui::ClipboardItem>) -> bool {
    let Some(item) = item else {
        return false;
    };
    item.text().is_some_and(|text| !text.is_empty()) || first_image(item).is_some()
}

fn gpui_to_image_format(format: gpui::ImageFormat) -> Option<image::ImageFormat> {
    match format {
        gpui::ImageFormat::Png => Some(image::ImageFormat::Png),
        gpui::ImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
        gpui::ImageFormat::Webp => Some(image::ImageFormat::WebP),
        gpui::ImageFormat::Gif => Some(image::ImageFormat::Gif),
        gpui::ImageFormat::Bmp => Some(image::ImageFormat::Bmp),
        gpui::ImageFormat::Tiff => Some(image::ImageFormat::Tiff),
        gpui::ImageFormat::Ico => Some(image::ImageFormat::Ico),
        gpui::ImageFormat::Pnm => Some(image::ImageFormat::Pnm),
        gpui::ImageFormat::Svg => None,
    }
}

fn image_to_gpui_format(format: image::ImageFormat) -> Option<gpui::ImageFormat> {
    match format {
        image::ImageFormat::Png => Some(gpui::ImageFormat::Png),
        image::ImageFormat::Jpeg => Some(gpui::ImageFormat::Jpeg),
        image::ImageFormat::WebP => Some(gpui::ImageFormat::Webp),
        image::ImageFormat::Gif => Some(gpui::ImageFormat::Gif),
        image::ImageFormat::Bmp => Some(gpui::ImageFormat::Bmp),
        image::ImageFormat::Tiff => Some(gpui::ImageFormat::Tiff),
        image::ImageFormat::Ico => Some(gpui::ImageFormat::Ico),
        image::ImageFormat::Pnm => Some(gpui::ImageFormat::Pnm),
        _ => None,
    }
}

fn decode_dynamic_image(image: &gpui::Image) -> Result<image::DynamicImage, String> {
    if let Some(format) = gpui_to_image_format(image.format) {
        if let Ok(decoded) = image::load_from_memory_with_format(&image.bytes, format) {
            return Ok(decoded);
        }
    }
    image::ImageReader::new(Cursor::new(&image.bytes))
        .with_guessed_format()
        .map_err(|error| format!("failed to inspect clipboard image: {error}"))?
        .decode()
        .map_err(|error| format!("failed to decode clipboard image: {error}"))
}

fn header_dimensions(bytes: &[u8], format: image::ImageFormat) -> Option<(u32, u32)> {
    image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .ok()
}

pub(crate) fn encode_image(
    image: &gpui::Image,
    target: Option<GetImageFormat>,
) -> Result<EncodedClipboardImage, String> {
    let target = target.unwrap_or(GetImageFormat::Png);
    let (target_format, target_gpui, mime_type, extension) = match target {
        GetImageFormat::Png => (
            image::ImageFormat::Png,
            gpui::ImageFormat::Png,
            "image/png",
            "png",
        ),
        GetImageFormat::Jpeg => (
            image::ImageFormat::Jpeg,
            gpui::ImageFormat::Jpeg,
            "image/jpeg",
            "jpg",
        ),
    };

    if image.format == target_gpui {
        if let Some((width, height)) = header_dimensions(&image.bytes, target_format) {
            return Ok(EncodedClipboardImage {
                bytes: image.bytes.clone(),
                mime_type,
                extension,
                width,
                height,
            });
        }
    }

    let decoded = decode_dynamic_image(image)?;
    let (width, height) = decoded.dimensions();
    let mut bytes = Vec::new();
    match target {
        GetImageFormat::Png => decoded
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .map_err(|error| format!("failed to encode clipboard image as PNG: {error}"))?,
        GetImageFormat::Jpeg => image::DynamicImage::ImageRgb8(decoded.to_rgb8())
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Jpeg)
            .map_err(|error| format!("failed to encode clipboard image as JPEG: {error}"))?,
    }

    Ok(EncodedClipboardImage {
        bytes,
        mime_type,
        extension,
        width,
        height,
    })
}

pub(crate) fn to_clipboard_image(encoded: EncodedClipboardImage) -> ClipboardImage {
    ClipboardImage {
        data: base64::engine::general_purpose::STANDARD.encode(&encoded.bytes),
        mime_type: encoded.mime_type.to_string(),
        width: encoded.width as f64,
        height: encoded.height as f64,
    }
}

pub(crate) fn read_clipboard_image(
    item: Option<&gpui::ClipboardItem>,
    target: Option<GetImageFormat>,
) -> Result<Option<ClipboardImage>, String> {
    let Some(image) = item.and_then(first_image) else {
        return Ok(None);
    };
    encode_image(image, target).map(|encoded| Some(to_clipboard_image(encoded)))
}

/// Preserves already web-safe raster formats (PNG, JPEG, WebP, GIF) and
/// transcodes other platform formats (such as macOS TIFF or Windows DIB/BMP)
/// to PNG.
pub(crate) fn normalize_pasted_image(image: &gpui::Image) -> Result<EncodedClipboardImage, String> {
    let preserved = match image.format {
        gpui::ImageFormat::Png => Some((image::ImageFormat::Png, "image/png", "png")),
        gpui::ImageFormat::Jpeg => Some((image::ImageFormat::Jpeg, "image/jpeg", "jpg")),
        gpui::ImageFormat::Webp => Some((image::ImageFormat::WebP, "image/webp", "webp")),
        gpui::ImageFormat::Gif => Some((image::ImageFormat::Gif, "image/gif", "gif")),
        _ => None,
    };
    if let Some((img_format, mime_type, extension)) = preserved {
        if let Some((width, height)) = header_dimensions(&image.bytes, img_format) {
            return Ok(EncodedClipboardImage {
                bytes: image.bytes.clone(),
                mime_type,
                extension,
                width,
                height,
            });
        }
    }
    encode_image(image, Some(GetImageFormat::Png))
}

pub(crate) fn materialize_pasted_image(
    image: &gpui::Image,
) -> Result<MaterializedClipboardFile, String> {
    let encoded = normalize_pasted_image(image)?;
    let dir = paste_temp_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("failed to create clipboard temp dir: {error}"))?;
    let seq = PASTED_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = format!(
        "clipboard-{}-{seq}.{}",
        std::process::id(),
        encoded.extension
    );
    let path = dir.join(&file_name);
    std::fs::write(&path, &encoded.bytes)
        .map_err(|error| format!("failed to write pasted clipboard image: {error}"))?;
    Ok(MaterializedClipboardFile {
        uri: path_to_file_uri(&path),
        mime_type: encoded.mime_type,
        file_name,
        file_size: encoded.bytes.len(),
        width: encoded.width,
        height: encoded.height,
    })
}

fn paste_temp_dir() -> PathBuf {
    std::env::temp_dir().join("rn-gpui-clipboard")
}

pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized = raw.replace('\\', "/");
    let mut encoded = String::with_capacity(normalized.len() + 12);
    encoded.push_str("file://");
    if !normalized.starts_with('/') {
        encoded.push('/');
    }
    for byte in normalized.as_bytes() {
        let keep = matches!(
            *byte,
            b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'~'
                | b'/'
                | b':'
        );
        if keep {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub(crate) fn decode_base64_image(input: &str) -> Result<gpui::Image, String> {
    let trimmed = input.trim();
    let payload = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((meta, data)) = rest.split_once(',') else {
            return Err("invalid image data URI: missing comma".to_string());
        };
        if !meta.ends_with(";base64") {
            return Err("image data URI must be base64-encoded".to_string());
        }
        data
    } else {
        trimmed
    };
    let compact: String = payload.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.is_empty() {
        return Err("clipboard image data is empty".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|error| format!("invalid base64 image data: {error}"))?;
    image_from_bytes(bytes)
}

pub(crate) fn image_from_bytes(bytes: Vec<u8>) -> Result<gpui::Image, String> {
    let detected = image::guess_format(&bytes)
        .map_err(|error| format!("unrecognized image format: {error}"))?;
    let format = image_to_gpui_format(detected)
        .ok_or_else(|| format!("unsupported clipboard image format: {detected:?}"))?;
    let id = gpui::hash(&bytes);
    Ok(gpui::Image { format, bytes, id })
}
