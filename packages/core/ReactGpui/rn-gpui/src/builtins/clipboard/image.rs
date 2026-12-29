use base64::Engine as _;
use image::{GenericImageView as _, ImageDecoder as _};
use std::io::{BufReader, Cursor, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::builtins::rn_gpui_specs::{ClipboardImage, GetImageFormat};

static PASTED_FILE_SEQ: AtomicU64 = AtomicU64::new(1);
static SAVE_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Upper bound on external image files read into memory for `Clipboard.hasImage`,
/// `Clipboard.getImage`, and raster transcoding.
pub(crate) const MAX_CLIPBOARD_IMAGE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const IMAGE_HEADER_PROBE_BYTES: usize = 64;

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
    pub(crate) mime_type: String,
    pub(crate) file_name: String,
    pub(crate) file_size: u64,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
}

impl MaterializedClipboardFile {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "uri": self.uri,
            "type": self.mime_type,
            "fileName": self.file_name,
            "fileSize": self.file_size,
        });
        if let (Some(width), Some(height)) = (self.width, self.height) {
            obj["width"] = serde_json::json!(width);
            obj["height"] = serde_json::json!(height);
        }
        obj
    }
}

pub(crate) fn first_image(item: &gpui::ClipboardItem) -> Option<&gpui::Image> {
    item.entries().iter().find_map(|entry| match entry {
        gpui::ClipboardEntry::Image(image) => Some(image),
        _ => None,
    })
}

pub(crate) fn external_paths(item: &gpui::ClipboardItem) -> Vec<&Path> {
    item.entries()
        .iter()
        .flat_map(|entry| match entry {
            gpui::ClipboardEntry::ExternalPaths(paths) => paths.paths(),
            _ => &[],
        })
        .map(PathBuf::as_path)
        .collect()
}

fn read_header_probe(
    file: &mut std::fs::File,
) -> Result<([u8; IMAGE_HEADER_PROBE_BYTES], usize), std::io::Error> {
    let mut buf = [0u8; IMAGE_HEADER_PROBE_BYTES];
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok((buf, filled))
}

fn probe_external_image_file(path: &Path) -> Option<(gpui::ImageFormat, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let len = metadata.len();
    if len == 0 || len > MAX_CLIPBOARD_IMAGE_FILE_BYTES {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let (header, filled) = read_header_probe(&mut file).ok()?;
    let detected = image::guess_format(&header[..filled]).ok()?;
    let format = image_to_gpui_format(detected)?;
    Some((format, len))
}

fn first_external_image_file(item: &gpui::ClipboardItem) -> Option<(&Path, gpui::ImageFormat)> {
    external_paths(item)
        .into_iter()
        .find_map(|path| probe_external_image_file(path).map(|(format, _)| (path, format)))
}

fn is_readable_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) && std::fs::File::open(path).is_ok()
}

pub(crate) fn has_pasteable_external_files(item: &gpui::ClipboardItem) -> bool {
    external_paths(item)
        .into_iter()
        .any(is_readable_regular_file)
}

pub(crate) fn has_image(item: Option<&gpui::ClipboardItem>) -> bool {
    let Some(item) = item else {
        return false;
    };
    first_image(item).is_some() || first_external_image_file(item).is_some()
}

pub(crate) fn has_pasteable_content(item: Option<&gpui::ClipboardItem>) -> bool {
    let Some(item) = item else {
        return false;
    };
    item.text().is_some_and(|text| !text.is_empty())
        || first_image(item).is_some()
        || has_pasteable_external_files(item)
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

fn web_safe_image_meta(format: image::ImageFormat) -> Option<&'static str> {
    match format {
        image::ImageFormat::Png => Some("image/png"),
        image::ImageFormat::Jpeg => Some("image/jpeg"),
        image::ImageFormat::WebP => Some("image/webp"),
        image::ImageFormat::Gif => Some("image/gif"),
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

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("failed to stat clipboard image file: {error}"))?;
    if !metadata.is_file() {
        return Err("clipboard image path is not a regular file".to_string());
    }
    if metadata.len() > MAX_CLIPBOARD_IMAGE_FILE_BYTES {
        return Err(format!(
            "clipboard image file exceeds {} byte limit",
            MAX_CLIPBOARD_IMAGE_FILE_BYTES
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("failed to open clipboard image file: {error}"))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_CLIPBOARD_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read clipboard image file: {error}"))?;
    if bytes.len() as u64 > MAX_CLIPBOARD_IMAGE_FILE_BYTES {
        return Err(format!(
            "clipboard image file exceeds {} byte limit",
            MAX_CLIPBOARD_IMAGE_FILE_BYTES
        ));
    }
    Ok(bytes)
}

pub(crate) fn read_clipboard_image(
    item: Option<&gpui::ClipboardItem>,
    target: Option<GetImageFormat>,
) -> Result<Option<ClipboardImage>, String> {
    let Some(item) = item else {
        return Ok(None);
    };
    if let Some(image) = first_image(item) {
        return encode_image(image, target).map(|encoded| Some(to_clipboard_image(encoded)));
    }
    let Some((path, format)) = first_external_image_file(item) else {
        return Ok(None);
    };
    let bytes = read_bounded_file(path)?;
    let image = gpui::Image {
        format,
        id: gpui::hash(&bytes),
        bytes,
    };
    encode_image(&image, target).map(|encoded| Some(to_clipboard_image(encoded)))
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

fn write_temp_clipboard_image(
    encoded: &EncodedClipboardImage,
) -> Result<(PathBuf, String), String> {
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
    Ok((path, file_name))
}

pub(crate) fn materialize_pasted_image(
    image: &gpui::Image,
) -> Result<MaterializedClipboardFile, String> {
    let encoded = normalize_pasted_image(image)?;
    let (path, file_name) = write_temp_clipboard_image(&encoded)?;
    Ok(MaterializedClipboardFile {
        uri: path_to_file_uri(&path),
        mime_type: encoded.mime_type.to_string(),
        file_name,
        file_size: encoded.bytes.len() as u64,
        width: Some(encoded.width),
        height: Some(encoded.height),
    })
}

fn transcoded_file_name(path: &Path, fallback: String, extension: &str) -> String {
    match path.file_stem().map(|stem| stem.to_string_lossy()) {
        Some(stem) if !stem.is_empty() => format!("{stem}.{extension}"),
        _ => fallback,
    }
}

fn materialize_external_path(path: &Path) -> Option<MaterializedClipboardFile> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())?;
    let file_size = metadata.len();
    let mut file = std::fs::File::open(path).ok()?;
    let (header, filled) = read_header_probe(&mut file).ok()?;

    if file_size > 0 && file_size <= MAX_CLIPBOARD_IMAGE_FILE_BYTES {
        if let Ok(detected) = image::guess_format(&header[..filled]) {
            if let Some(mime_type) = web_safe_image_meta(detected) {
                if file.seek(SeekFrom::Start(0)).is_ok() {
                    if let Ok((width, height)) =
                        image::ImageReader::with_format(BufReader::new(file), detected)
                            .into_dimensions()
                    {
                        return Some(MaterializedClipboardFile {
                            uri: path_to_file_uri(path),
                            mime_type: mime_type.to_string(),
                            file_name,
                            file_size,
                            width: Some(width),
                            height: Some(height),
                        });
                    }
                }
            } else if let Some(gpui_format) = image_to_gpui_format(detected) {
                match read_bounded_file(path).and_then(|bytes| {
                    let img = gpui::Image {
                        format: gpui_format,
                        id: gpui::hash(&bytes),
                        bytes,
                    };
                    let encoded = normalize_pasted_image(&img)?;
                    let (temp_path, temp_name) = write_temp_clipboard_image(&encoded)?;
                    Ok((encoded, temp_path, temp_name))
                }) {
                    Ok((encoded, temp_path, temp_name)) => {
                        return Some(MaterializedClipboardFile {
                            uri: path_to_file_uri(&temp_path),
                            mime_type: encoded.mime_type.to_string(),
                            file_name: transcoded_file_name(path, temp_name, encoded.extension),
                            file_size: encoded.bytes.len() as u64,
                            width: Some(encoded.width),
                            height: Some(encoded.height),
                        });
                    }
                    Err(error) => {
                        log::warn!(
                            "[clipboard] failed to transcode pasted external image {}: {error}",
                            path.display()
                        );
                        return None;
                    }
                }
            }
        }
    }

    let detected_mime = crate::file_drop::mime_type(path);
    let mime_type = if detected_mime.is_empty() {
        "application/octet-stream"
    } else {
        detected_mime
    };
    Some(MaterializedClipboardFile {
        uri: path_to_file_uri(path),
        mime_type: mime_type.to_string(),
        file_name,
        file_size,
        width: None,
        height: None,
    })
}

pub(crate) fn materialize_pasted_external_paths(
    item: &gpui::ClipboardItem,
) -> Vec<MaterializedClipboardFile> {
    external_paths(item)
        .into_iter()
        .filter_map(materialize_external_path)
        .collect()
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

const VECTOR_EXT: &str = "svg";

fn is_vector_markup(bytes: &[u8]) -> bool {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let start = trimmed
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    let sample = &trimmed[start..trimmed.len().min(start + 512)];
    let lower = String::from_utf8_lossy(sample).to_ascii_lowercase();
    lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg"))
}

/// Decodes raster image bytes, applies EXIF orientation, and encodes the first
/// frame as PNG so macOS and Windows clipboard consumers paste reliably.
pub(crate) fn normalize_image_bytes_to_png(bytes: &[u8]) -> Result<gpui::Image, String> {
    if is_vector_markup(bytes) {
        return Err(format!(
            "unsupported clipboard image format: {VECTOR_EXT} cannot be copied as PNG"
        ));
    }
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("failed to inspect image: {error}"))?;
    if reader.format().is_none() {
        return Err("unrecognized image format".to_string());
    }
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| format!("failed to decode image: {error}"))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut dynamic = image::DynamicImage::from_decoder(decoder)
        .map_err(|error| format!("failed to decode image: {error}"))?;
    dynamic.apply_orientation(orientation);

    let mut png_bytes = Vec::new();
    dynamic
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|error| format!("failed to encode image as PNG: {error}"))?;
    Ok(gpui::Image::from_bytes(gpui::ImageFormat::Png, png_bytes))
}

pub(crate) fn infer_extension_from_bytes(bytes: &[u8]) -> &'static str {
    if let Ok(format) = image::guess_format(bytes) {
        return match format {
            image::ImageFormat::Png => "png",
            image::ImageFormat::Jpeg => "jpg",
            image::ImageFormat::WebP => "webp",
            image::ImageFormat::Gif => "gif",
            image::ImageFormat::Bmp => "bmp",
            image::ImageFormat::Tiff => "tiff",
            image::ImageFormat::Ico => "ico",
            image::ImageFormat::Pnm => "pnm",
            image::ImageFormat::Avif => "avif",
            _ => "png",
        };
    }
    if is_vector_markup(bytes) {
        return VECTOR_EXT;
    }
    "png"
}

fn has_safe_extension(name: &str) -> Option<(String, &str)> {
    let (raw_stem, ext) = name.rsplit_once('.')?;
    let stem = raw_stem.trim_start_matches('.').trim_end();
    if stem.is_empty()
        || ext.is_empty()
        || ext.len() > 8
        || !ext.chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    Some((stem.to_string(), ext))
}

pub(crate) fn sanitize_suggested_name(suggested_name: Option<&str>, bytes: &[u8]) -> String {
    let inferred_ext = infer_extension_from_bytes(bytes);
    let fallback = format!("image.{inferred_ext}");
    let Some(raw) = suggested_name else {
        return fallback;
    };

    let no_controls: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    let Some(segment) = no_controls
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .next_back()
    else {
        return fallback;
    };

    let cleaned: String = segment
        .chars()
        .filter(|ch| !matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return fallback;
    }

    let without_trailing_dots = cleaned.trim_end_matches('.');
    if without_trailing_dots.is_empty() {
        return fallback;
    }

    if let Some((stem, ext)) = has_safe_extension(without_trailing_dots) {
        return format!("{stem}.{ext}");
    }
    if without_trailing_dots.starts_with('.') {
        return fallback;
    }

    let stem = without_trailing_dots.trim_end();
    if stem.is_empty() {
        return fallback;
    }
    format!("{stem}.{inferred_ext}")
}

#[cfg(target_os = "linux")]
fn xdg_download_dir(home: &Path) -> Option<PathBuf> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let contents = std::fs::read_to_string(config_dir.join("user-dirs.dirs")).ok()?;
    for line in contents.lines() {
        let trimmed = line.trim();
        let Some(value) = trimmed.strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let unquoted = value.trim().trim_matches('"');
        if unquoted.is_empty() {
            return None;
        }
        let expanded = if let Some(rest) = unquoted.strip_prefix("$HOME") {
            home.join(rest.trim_start_matches('/'))
        } else {
            PathBuf::from(unquoted)
        };
        if expanded.is_dir() {
            return Some(expanded);
        }
    }
    None
}

pub(crate) fn default_save_directory() -> PathBuf {
    #[cfg(target_os = "windows")]
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let home = std::env::var_os("HOME").map(PathBuf::from);

    if let Some(home) = home {
        #[cfg(target_os = "linux")]
        if let Some(downloads) = xdg_download_dir(&home) {
            return downloads;
        }
        let downloads = home.join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
        if home.is_dir() {
            return home;
        }
    }

    std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir())
}

pub(crate) fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let (mut tmp_file, tmp_path) = loop {
        let seq = SAVE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".rn-gpui-save-{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (file, candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("failed to create temporary file: {error}")),
        }
    };

    if let Err(error) = tmp_file.write_all(bytes).and_then(|()| tmp_file.sync_all()) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write image file: {error}"));
    }
    drop(tmp_file);

    if let Err(error) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to save image file: {error}"));
    }
    Ok(())
}
