use gpui::{
    http_client::{HttpClient, Url},
    App,
};
use rn_gpui_sys::{ffi, IMAGE_CACHE_QUERY_HANDLER, IMAGE_HANDLER};
#[cfg(feature = "test-driver")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    io::Cursor,
    sync::{Mutex, OnceLock},
};

#[cfg(feature = "test-driver")]
static IMAGE_LOADS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "test-driver")]
pub(crate) fn loads_in_flight() -> usize {
    IMAGE_LOADS_IN_FLIGHT.load(Ordering::Relaxed)
}

#[cfg(feature = "test-driver")]
struct ImageLoadActivity;

#[cfg(feature = "test-driver")]
impl Drop for ImageLoadActivity {
    fn drop(&mut self) {
        IMAGE_LOADS_IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn file_uri_path(uri: &str) -> Option<std::path::PathBuf> {
    if let Some(asset_path) = uri.strip_prefix("file://assets/") {
        let relative_path = std::path::Path::new(asset_path);
        if relative_path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        }) {
            return None;
        }
        let assets_dir = crate::resources::default_assets_dir().or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|cwd| crate::resources::assets_in(&cwd))
        })?;
        return Some(assets_dir.join(relative_path));
    }
    let url = uri.parse::<Url>().ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

/// Rewrites a dev-server asset URL so Metro serves it.
///
/// Metro keeps the relative path for a module under `node_modules`, so the URL
/// its clients build carries a literal `../..`
/// (`/assets/../../node_modules/.../close.png`). Metro parses the request with
/// `new URL(req.url, "resolve://")`, and WHATWG URL normalization collapses
/// that to `/node_modules/...`, which no longer matches its `/assets/` route,
/// so the request 404s. Encoding only the dots is not enough — `%2E%2E/` is
/// also a dot segment — so the separator is encoded as well (`..%2F`), which
/// survives parsing and still decodes to `../..` for Metro's asset lookup.
///
/// Only `/assets/` URLs are touched; Metro's own file routes and every other
/// URI are returned unchanged.
pub(crate) fn dev_server_asset_url(uri: &str) -> Cow<'_, str> {
    let Some(rest) = uri
        .strip_prefix("http://")
        .or_else(|| uri.strip_prefix("https://"))
    else {
        return Cow::Borrowed(uri);
    };
    let Some(assets) = rest.find("/assets/") else {
        return Cow::Borrowed(uri);
    };
    let path_start = uri.len() - rest.len() + assets;
    let (head, tail) = uri.split_at(path_start);
    let (path, query) = match tail.find('?') {
        Some(index) => tail.split_at(index),
        None => (tail, ""),
    };
    if !path.contains("../") {
        return Cow::Borrowed(uri);
    }
    Cow::Owned(format!(
        "{head}{}{query}",
        path.replace("../", "..%2F").replace("./", ".%2F")
    ))
}

const IMAGE_CACHE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct ImageByteCache {
    entries: HashMap<String, Vec<u8>>,
    insertion_order: VecDeque<String>,
    byte_count: usize,
}

static IMAGE_BYTES: OnceLock<Mutex<ImageByteCache>> = OnceLock::new();

fn byte_cache() -> &'static Mutex<ImageByteCache> {
    IMAGE_BYTES.get_or_init(|| Mutex::new(ImageByteCache::default()))
}

pub(crate) fn clear_cache() {
    if let Some(cache) = IMAGE_BYTES.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.entries.clear();
            guard.entries.shrink_to_fit();
            guard.insertion_order.clear();
            guard.insertion_order.shrink_to_fit();
            guard.byte_count = 0;
        }
    }
}

pub(crate) fn cached_bytes(uri: &str) -> Option<Vec<u8>> {
    byte_cache().lock().ok()?.entries.get(uri).cloned()
}

pub(crate) fn cache_bytes(uri: String, bytes: Vec<u8>) {
    if bytes.len() > IMAGE_CACHE_LIMIT {
        return;
    }
    if let Ok(mut cache) = byte_cache().lock() {
        if let Some(old_bytes) = cache.entries.remove(&uri) {
            cache.byte_count -= old_bytes.len();
            cache.insertion_order.retain(|entry| entry != &uri);
        }
        while cache.byte_count + bytes.len() > IMAGE_CACHE_LIMIT {
            let Some(old_uri) = cache.insertion_order.pop_front() else {
                break;
            };
            if let Some(old_bytes) = cache.entries.remove(&old_uri) {
                cache.byte_count -= old_bytes.len();
            }
        }
        cache.byte_count += bytes.len();
        cache.insertion_order.push_back(uri.clone());
        cache.entries.insert(uri, bytes);
    }
}

enum ImageDispatch {
    Pending(Vec<(String, u64)>),
    Ready {
        executor: gpui::BackgroundExecutor,
        client: std::sync::Arc<dyn HttpClient>,
    },
}

static IMAGE_DISPATCH: OnceLock<Mutex<ImageDispatch>> = OnceLock::new();

fn image_dispatch() -> &'static Mutex<ImageDispatch> {
    IMAGE_DISPATCH.get_or_init(|| Mutex::new(ImageDispatch::Pending(Vec::new())))
}

fn spawn_image_load(
    executor: &gpui::BackgroundExecutor,
    client: std::sync::Arc<dyn HttpClient>,
    uri: String,
    request_id: u64,
) {
    #[cfg(feature = "test-driver")]
    IMAGE_LOADS_IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
    executor
        .spawn(async move {
            #[cfg(feature = "test-driver")]
            let _activity = ImageLoadActivity;
            let result = load_dimensions(&uri, client, request_id).await;
            match result {
                Ok((width, height)) => ffi::rn_gpui_on_image_load_result(
                    request_id,
                    f64::from(width),
                    f64::from(height),
                    String::new(),
                ),
                Err(error) => ffi::rn_gpui_on_image_load_result(request_id, 0.0, 0.0, error),
            }
        })
        .detach();
}

fn enqueue_or_dispatch(
    state: &Mutex<ImageDispatch>,
    uri: String,
    request_id: u64,
    dispatch: impl FnOnce(&gpui::BackgroundExecutor, std::sync::Arc<dyn HttpClient>, String, u64),
) {
    let ready = {
        let mut guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *guard {
            ImageDispatch::Pending(queue) => {
                queue.push((uri, request_id));
                return;
            }
            ImageDispatch::Ready { executor, client } => (executor.clone(), client.clone()),
        }
    };
    dispatch(&ready.0, ready.1, uri, request_id);
}

fn activate_dispatch(
    state: &Mutex<ImageDispatch>,
    executor: gpui::BackgroundExecutor,
    client: std::sync::Arc<dyn HttpClient>,
    mut dispatch: impl FnMut(&gpui::BackgroundExecutor, std::sync::Arc<dyn HttpClient>, String, u64),
) {
    let queued = {
        let mut guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::mem::replace(
            &mut *guard,
            ImageDispatch::Ready {
                executor: executor.clone(),
                client: client.clone(),
            },
        );
        match previous {
            ImageDispatch::Pending(queue) => queue,
            ImageDispatch::Ready { .. } => Vec::new(),
        }
    };
    for (uri, request_id) in queued {
        dispatch(&executor, client.clone(), uri, request_id);
    }
}

/// Registers the image cache and a queueing loader before the GPUI app starts
/// so early JS `Image.getSize` / `Image.prefetch` calls defer cleanly until
/// [`install`] attaches the executor.
pub fn install_early() {
    let _ = IMAGE_CACHE_QUERY_HANDLER.set(Box::new(|uri| cached_bytes(uri).is_some()));
    let _ = IMAGE_HANDLER.set(Box::new(|uri, request_id| {
        enqueue_or_dispatch(image_dispatch(), uri, request_id, spawn_image_load);
    }));
}

pub fn install(cx: &App) {
    install_early();
    activate_dispatch(
        image_dispatch(),
        cx.background_executor().clone(),
        cx.http_client(),
        spawn_image_load,
    );
}

async fn load_dimensions(
    uri: &str,
    client: std::sync::Arc<dyn HttpClient>,
    request_id: u64,
) -> Result<(u32, u32), String> {
    let bytes = load_bytes_reporting(uri, client, &mut |loaded, total| {
        ffi::rn_gpui_on_image_progress(request_id, loaded, total);
    })
    .await?;
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?
        .into_dimensions()
        .map_err(|error| error.to_string())
}

/// The encoded bytes of an image source: a `data:` URI, a file, a Metro asset
/// URL, any http(s) URL, or a plain path.
pub(crate) async fn load_bytes(
    uri: &str,
    client: std::sync::Arc<dyn HttpClient>,
) -> Result<Vec<u8>, String> {
    load_bytes_reporting(uri, client, &mut |_, _| {}).await
}

/// `load_bytes`, calling `progress(loaded, total)` as an http body arrives;
/// `total` is `-1` when the server did not say.
async fn load_bytes_reporting(
    uri: &str,
    client: std::sync::Arc<dyn HttpClient>,
    progress: &mut (dyn FnMut(i64, i64) + Send),
) -> Result<Vec<u8>, String> {
    let bytes = if let Some(bytes) = cached_bytes(uri) {
        bytes
    } else if let Some(data) = uri.strip_prefix("data:") {
        use base64::Engine;
        let (metadata, payload) = data
            .split_once(',')
            .ok_or_else(|| "invalid image data URI".to_owned())?;
        if !metadata.ends_with(";base64") {
            return Err("only base64 image data URIs are supported".into());
        }
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|error| error.to_string())?
    } else if uri.starts_with("file://") {
        std::fs::read(file_uri_path(uri).ok_or_else(|| "invalid file URI".to_owned())?)
            .map_err(|error| error.to_string())?
    } else if uri.starts_with("http://") || uri.starts_with("https://") {
        use futures::AsyncReadExt;
        let request_url = dev_server_asset_url(uri);
        let mut response = client
            .get(&request_url, ().into(), true)
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("image request failed with {}", response.status()));
        }
        let total = response
            .headers()
            .get(gpui::http_client::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(-1);
        let mut bytes = Vec::new();
        let mut chunk = vec![0u8; 16 * 1024];
        let mut last_report = std::time::Instant::now();
        loop {
            let read = response
                .body_mut()
                .read(&mut chunk)
                .await
                .map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
            if last_report.elapsed() >= std::time::Duration::from_millis(50) {
                last_report = std::time::Instant::now();
                progress(bytes.len() as i64, total);
            }
        }
        progress(bytes.len() as i64, total);
        bytes
    } else {
        std::fs::read(uri).map_err(|error| error.to_string())?
    };

    cache_bytes(uri.to_owned(), bytes.clone());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::dev_server_asset_url;
    use gpui::http_client::Url;

    /// The path Metro actually routes on, after its own URL parsing: the
    /// `/assets/` prefix must survive, and the decoded asset path must still be
    /// the relative one Metro resolves against the project root. Metro decodes
    /// each segment (`Server.js` maps `decodeURIComponent`), so this does too.
    fn metro_asset_path(url: &str) -> Option<String> {
        let parsed = Url::parse(url).ok()?;
        let joined = parsed
            .path_segments()?
            .map(percent_decode)
            .collect::<Vec<_>>()
            .join("/");
        if !joined.starts_with("assets/") {
            return None;
        }
        joined.strip_prefix("assets/").map(str::to_owned)
    }

    /// Minimal `decodeURIComponent`, enough for the segments these URLs carry.
    fn percent_decode(segment: &str) -> String {
        let bytes = segment.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
            }
            out.push(bytes[index]);
            index += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    const CLOSE: &str = "http://localhost:8082/assets/../../node_modules/react-native/Libraries/LogBox/UI/LogBoxImages/close.png?platform=desktop&hash=369745d4a4a6fa62fa0ed495f89aa964";

    #[test]
    fn relative_node_modules_asset_survives_metro_parsing() {
        let rewritten = dev_server_asset_url(CLOSE);
        assert!(
            rewritten.contains("..%2F..%2F"),
            "expected encoded separators, got {rewritten}"
        );
        assert_eq!(
            metro_asset_path(&rewritten).as_deref(),
            Some("../../node_modules/react-native/Libraries/LogBox/UI/LogBoxImages/close.png")
        );
    }

    #[test]
    fn the_unencoded_form_is_normalized_away() {
        // Guards the reason the rewrite exists: without it Metro never sees an
        // `/assets/` path at all.
        assert_eq!(metro_asset_path(CLOSE), None);
    }

    #[test]
    fn encoding_only_the_dots_is_not_enough() {
        // `%2E%2E/` is still a dot segment to WHATWG URL, so the separator has
        // to be encoded too.
        let dots_only = CLOSE.replace("../", "%2E%2E/");
        assert_eq!(metro_asset_path(&dots_only), None);
    }

    #[test]
    fn query_string_is_preserved() {
        let rewritten = dev_server_asset_url(CLOSE);
        assert!(rewritten.ends_with("?platform=desktop&hash=369745d4a4a6fa62fa0ed495f89aa964"));
    }

    #[test]
    fn ordinary_asset_urls_are_unchanged() {
        let plain = "http://localhost:8082/assets/node_modules/react-native/x.png?platform=desktop";
        assert_eq!(dev_server_asset_url(plain), plain);
    }

    #[test]
    fn relative_path_outside_the_assets_route_is_unchanged() {
        let source = "http://localhost:8082/../../node_modules/react-native/x.png";
        assert_eq!(dev_server_asset_url(source), source);
    }

    #[test]
    fn non_http_urls_are_unchanged() {
        for uri in [
            "file://assets/../../evil.png",
            "/assets/../../node_modules/x.png",
            "data:image/png;base64,AAAA",
            "https://example.test/other/../../x.png",
        ] {
            assert_eq!(
                dev_server_asset_url(uri),
                uri,
                "{uri} must not be rewritten"
            );
        }
    }

    #[test]
    fn single_parent_segment_is_encoded() {
        let rewritten = dev_server_asset_url("http://localhost:8082/assets/../Images/x.png");
        assert_eq!(
            metro_asset_path(&rewritten).as_deref(),
            Some("../Images/x.png")
        );
    }

    #[test]
    fn image_byte_cache_is_bounded_to_16mb() {
        assert_eq!(super::IMAGE_CACHE_LIMIT, 16 * 1024 * 1024);
    }

    #[gpui::test]
    fn early_image_loads_queue_until_install_and_drain_in_order(cx: &mut gpui::TestAppContext) {
        use std::sync::{Arc, Mutex};

        let state = Mutex::new(super::ImageDispatch::Pending(Vec::new()));
        let dispatched = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));

        for (uri, id) in [("file:///a.png", 1), ("file:///b.png", 2)] {
            let seen = dispatched.clone();
            super::enqueue_or_dispatch(&state, uri.to_string(), id, move |_, _, u, rid| {
                seen.lock().unwrap().push((u, rid));
            });
        }
        assert!(
            dispatched.lock().unwrap().is_empty(),
            "requests before install must queue instead of dispatching"
        );

        let (executor, client) =
            cx.update(|cx| (cx.background_executor().clone(), cx.http_client()));
        let seen = dispatched.clone();
        super::activate_dispatch(&state, executor, client, move |_, _, u, rid| {
            seen.lock().unwrap().push((u, rid));
        });
        assert_eq!(
            *dispatched.lock().unwrap(),
            vec![
                ("file:///a.png".to_string(), 1),
                ("file:///b.png".to_string(), 2)
            ]
        );

        // Subsequent requests after install dispatch immediately.
        let seen = dispatched.clone();
        super::enqueue_or_dispatch(
            &state,
            "file:///c.png".to_string(),
            3,
            move |_, _, u, rid| {
                seen.lock().unwrap().push((u, rid));
            },
        );
        assert_eq!(
            *dispatched.lock().unwrap(),
            vec![
                ("file:///a.png".to_string(), 1),
                ("file:///b.png".to_string(), 2),
                ("file:///c.png".to_string(), 3),
            ]
        );
    }
}
