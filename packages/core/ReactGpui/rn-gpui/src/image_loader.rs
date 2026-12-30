use gpui::{
    http_client::{
        http::{self, HeaderValue, StatusCode},
        AsyncBody, HttpClient, Response, Url,
    },
    App,
};
use rn_gpui_sys::{ffi, IMAGE_CACHE_QUERY_HANDLER, IMAGE_HANDLER};
#[cfg(feature = "test-driver")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    io::Cursor,
    sync::{Arc, Mutex, OnceLock},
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
    entries: HashMap<String, Arc<Vec<u8>>>,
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

/// Canonicalizes an image URI so Fabric `image_loader` and GPUI's
/// `http::Request::uri().to_string()` derive identical cache/coalescing keys,
/// including for pathless HTTP(S) URLs (`https://host` -> `https://host/`,
/// `https://host?q=1` -> `https://host/?q=1`) and Metro relative asset URLs.
fn cache_key(uri: &str) -> Cow<'_, str> {
    let rewritten = dev_server_asset_url(uri);
    let scheme_len = if rewritten.starts_with("http://") {
        7
    } else if rewritten.starts_with("https://") {
        8
    } else {
        return rewritten;
    };
    let rest = &rewritten[scheme_len..];
    let split_at = rest.find(['/', '?', '#']);
    match split_at {
        Some(idx) if rest.as_bytes()[idx] == b'/' => rewritten,
        Some(idx) => {
            let insert_pos = scheme_len + idx;
            let mut normalized = String::with_capacity(rewritten.len() + 1);
            normalized.push_str(&rewritten[..insert_pos]);
            normalized.push('/');
            normalized.push_str(&rewritten[insert_pos..]);
            Cow::Owned(normalized)
        }
        None if !rest.is_empty() => Cow::Owned(format!("{rewritten}/")),
        None => rewritten,
    }
}

pub(crate) fn cached_bytes(uri: &str) -> Option<Vec<u8>> {
    let key = cache_key(uri);
    byte_cache()
        .lock()
        .ok()?
        .entries
        .get(key.as_ref())
        .map(|bytes| bytes.as_ref().clone())
}

fn cached_bytes_arc(key: &str) -> Option<Arc<Vec<u8>>> {
    byte_cache().lock().ok()?.entries.get(key).cloned()
}

pub(crate) fn remove_cached_bytes(uri: &str) {
    let key = cache_key(uri);
    if let Some(cache) = IMAGE_BYTES.get() {
        if let Ok(mut guard) = cache.lock() {
            if let Some(old_bytes) = guard.entries.remove(key.as_ref()) {
                guard.byte_count = guard.byte_count.saturating_sub(old_bytes.len());
                guard.insertion_order.retain(|entry| entry != key.as_ref());
            }
        }
    }
}

fn cache_bytes_arc(uri: String, bytes: Arc<Vec<u8>>) {
    if bytes.is_empty() || bytes.len() > IMAGE_CACHE_LIMIT {
        return;
    }
    let key = cache_key(&uri).into_owned();
    if let Ok(mut cache) = byte_cache().lock() {
        if let Some(old_bytes) = cache.entries.remove(&key) {
            cache.byte_count -= old_bytes.len();
            cache.insertion_order.retain(|entry| entry != &key);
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
        cache.insertion_order.push_back(key.clone());
        cache.entries.insert(key, bytes);
    }
}

pub(crate) fn cache_bytes(uri: String, bytes: Vec<u8>) {
    cache_bytes_arc(uri, Arc::new(bytes));
}

#[derive(Clone)]
struct HttpImageResponse {
    status: StatusCode,
    body: Arc<Vec<u8>>,
    total_bytes: i64,
}

enum InFlightResult {
    Ready(Result<HttpImageResponse, String>),
    Retry,
}

struct InFlightEntry {
    waiters: Vec<futures::channel::oneshot::Sender<InFlightResult>>,
}

static IN_FLIGHT_HTTP: OnceLock<Mutex<HashMap<String, InFlightEntry>>> = OnceLock::new();

fn in_flight_http() -> &'static Mutex<HashMap<String, InFlightEntry>> {
    IN_FLIGHT_HTTP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightLeaderGuard {
    key: String,
    finished: bool,
}

impl InFlightLeaderGuard {
    fn finish(mut self, result: Result<HttpImageResponse, String>) {
        self.finished = true;
        if let Ok(response) = &result {
            if response.status.is_success() && !response.body.is_empty() {
                cache_bytes_arc(self.key.clone(), response.body.clone());
            }
        }
        let waiters = in_flight_http()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key)
            .map(|entry| entry.waiters)
            .unwrap_or_default();
        for waiter in waiters {
            let _ = waiter.send(InFlightResult::Ready(result.clone()));
        }
    }
}

impl Drop for InFlightLeaderGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let waiters = in_flight_http()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key)
            .map(|entry| entry.waiters)
            .unwrap_or_default();
        for waiter in waiters {
            let _ = waiter.send(InFlightResult::Retry);
        }
    }
}

async fn fetch_http_image(
    uri: &str,
    client: Arc<dyn HttpClient>,
    mut progress: Option<&mut (dyn FnMut(i64, i64) + Send)>,
) -> Result<HttpImageResponse, String> {
    let key = cache_key(uri).into_owned();
    loop {
        if let Some(bytes) = cached_bytes_arc(&key) {
            let len = bytes.len() as i64;
            if let Some(cb) = progress.as_mut() {
                cb(len, len);
            }
            return Ok(HttpImageResponse {
                status: StatusCode::OK,
                body: bytes,
                total_bytes: len,
            });
        }

        let waiter_rx = {
            let mut map = in_flight_http()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = map.get_mut(&key) {
                let (tx, rx) = futures::channel::oneshot::channel();
                entry.waiters.push(tx);
                Some(rx)
            } else {
                map.insert(
                    key.clone(),
                    InFlightEntry {
                        waiters: Vec::new(),
                    },
                );
                None
            }
        };

        if let Some(rx) = waiter_rx {
            match rx.await {
                Ok(InFlightResult::Ready(result)) => {
                    if let (Ok(response), Some(cb)) = (&result, progress.as_mut()) {
                        if response.status.is_success() {
                            cb(response.body.len() as i64, response.total_bytes);
                        }
                    }
                    return result;
                }
                Ok(InFlightResult::Retry) | Err(_) => continue,
            }
        }

        let guard = InFlightLeaderGuard {
            key: key.clone(),
            finished: false,
        };

        // Re-check after claiming leadership in case a prior leader populated
        // the byte cache right before releasing its in-flight slot.
        if let Some(bytes) = cached_bytes_arc(&key) {
            let len = bytes.len() as i64;
            let response = HttpImageResponse {
                status: StatusCode::OK,
                body: bytes,
                total_bytes: len,
            };
            guard.finish(Ok(response.clone()));
            if let Some(cb) = progress.as_mut() {
                cb(len, len);
            }
            return Ok(response);
        }

        let outcome = async {
            use futures::AsyncReadExt;
            let mut response = client
                .get(&key, ().into(), true)
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status();
            let total = response
                .headers()
                .get(http::header::CONTENT_LENGTH)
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
                if status.is_success()
                    && last_report.elapsed() >= std::time::Duration::from_millis(50)
                {
                    last_report = std::time::Instant::now();
                    if let Some(cb) = progress.as_mut() {
                        cb(bytes.len() as i64, total);
                    }
                }
            }
            if status.is_success() {
                if let Some(cb) = progress.as_mut() {
                    cb(bytes.len() as i64, total);
                }
            }
            Ok(HttpImageResponse {
                status,
                body: Arc::new(bytes),
                total_bytes: total,
            })
        }
        .await;

        guard.finish(outcome.clone());
        return outcome;
    }
}

struct CoalescingImageHttpClient {
    inner: Arc<dyn HttpClient>,
}

impl HttpClient for CoalescingImageHttpClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        self.inner.user_agent()
    }

    fn proxy(&self) -> Option<&Url> {
        self.inner.proxy()
    }

    fn send(
        &self,
        request: http::Request<AsyncBody>,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        let uri = request.uri().to_string();
        let is_plain_http_get = request.method() == http::Method::GET
            && request.headers().is_empty()
            && (uri.starts_with("http://") || uri.starts_with("https://"));
        if !is_plain_http_get {
            return self.inner.send(request);
        }
        let inner = self.inner.clone();
        Box::pin(async move {
            let fetched = fetch_http_image(&uri, inner, None)
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            let body: Vec<u8> = (*fetched.body).clone();
            let mut builder = http::Response::builder().status(fetched.status);
            if fetched.total_bytes >= 0 {
                builder = builder.header(http::header::CONTENT_LENGTH, fetched.total_bytes);
            } else {
                builder = builder.header(http::header::CONTENT_LENGTH, body.len());
            }
            Ok(builder.body(AsyncBody::from_bytes(body.into()))?)
        })
    }
}

/// Wraps `inner` so GPUI `ImageAssetLoader` GETs share the same byte cache and
/// in-flight coalescing map as Fabric's `ImageManager` (`image_loader`).
///
/// Caches wrappers per `inner` instance and returns `inner` unchanged if it is
/// already a `CoalescingImageHttpClient`, preventing recursive-wrap deadlock
/// and per-miss allocations.
pub(crate) fn shared_http_client(inner: Arc<dyn HttpClient>) -> Arc<dyn HttpClient> {
    type Entry = (
        std::sync::Weak<dyn HttpClient>,
        Arc<CoalescingImageHttpClient>,
    );
    static WRAPPERS: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
    let cache = WRAPPERS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.retain(|(weak_inner, _)| weak_inner.strong_count() > 0);
    for (weak_inner, wrapped) in guard.iter() {
        let wrapped_dyn: Arc<dyn HttpClient> = wrapped.clone();
        if Arc::ptr_eq(&wrapped_dyn, &inner) {
            return inner;
        }
        if weak_inner
            .upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, &inner))
        {
            return wrapped_dyn;
        }
    }
    let wrapped = Arc::new(CoalescingImageHttpClient {
        inner: inner.clone(),
    });
    guard.push((Arc::downgrade(&inner), wrapped.clone()));
    wrapped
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
    let parsed = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())
        .and_then(|reader| reader.into_dimensions().map_err(|error| error.to_string()));
    if parsed.is_err() {
        remove_cached_bytes(uri);
    }
    parsed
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
        let fetched = fetch_http_image(uri, client, Some(progress)).await?;
        if !fetched.status.is_success() {
            return Err(format!("image request failed with {}", fetched.status));
        }
        return Ok((*fetched.body).clone());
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

    #[test]
    fn concurrent_loads_of_same_url_issue_single_upstream_request() {
        use gpui::http_client::{FakeHttpClient, HttpClient, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let png = vec![0x89, 0x50, 0x4e, 0x47, 1, 2, 3, 4];
        let upstream_calls = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let (started_tx, started_rx) = futures::channel::oneshot::channel::<()>();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));

        let client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let png = png.clone();
            let upstream_calls = upstream_calls.clone();
            let release_rx = release_rx.clone();
            let started_tx = started_tx.clone();
            move |_| {
                upstream_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = release_rx.lock().unwrap().take();
                let body = png.clone();
                async move {
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(Response::builder().status(200).body(body.into()).unwrap())
                }
            }
        });

        let url = "https://coalesce.test/concurrent-duplicate.png";
        let results = futures::executor::block_on(async {
            let futs = (0..10).map(|_| super::load_bytes(url, client.clone()));
            let releaser = async move {
                let _ = started_rx.await;
                let _ = release_tx.send(());
            };
            let (results, ()) =
                futures::future::join(futures::future::join_all(futs), releaser).await;
            results
        });

        assert_eq!(
            upstream_calls.load(Ordering::SeqCst),
            1,
            "10 concurrent loads of the same URL must issue only 1 upstream HTTP request"
        );
        for result in results {
            assert_eq!(result.expect("load should succeed"), png);
        }
    }

    #[test]
    fn failed_image_fetch_is_not_cached_and_retries_upstream() {
        use gpui::http_client::{FakeHttpClient, HttpClient, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let png = vec![0x89, 0x50, 0x4e, 0x47, 9, 8, 7, 6];
        let calls = Arc::new(AtomicUsize::new(0));
        let client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let png = png.clone();
            let calls = calls.clone();
            move |_| {
                let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let body = png.clone();
                async move {
                    if attempt == 1 {
                        Ok(Response::builder()
                            .status(503)
                            .body("unavailable".into())
                            .unwrap())
                    } else {
                        Ok(Response::builder().status(200).body(body.into()).unwrap())
                    }
                }
            }
        });

        let url = "https://coalesce.test/retry-after-503.png";
        let first = futures::executor::block_on(super::load_bytes(url, client.clone()));
        assert!(first.is_err(), "503 response must return an error");
        assert!(
            super::cached_bytes(url).is_none(),
            "failed response must not populate image byte cache"
        );

        let second = futures::executor::block_on(super::load_bytes(url, client));
        assert_eq!(second.expect("second attempt should succeed"), png);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_in_flight_leader_hands_off_to_waiting_follower() {
        use futures::future::FutureExt;
        use gpui::http_client::{FakeHttpClient, HttpClient, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let png = vec![0x89, 0x50, 0x4e, 0x47, 4, 3, 2, 1];
        let calls = Arc::new(AtomicUsize::new(0));
        let client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let png = png.clone();
            let calls = calls.clone();
            move |_| {
                let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let body = png.clone();
                async move {
                    if attempt == 1 {
                        // Never completes; the leader will be dropped.
                        futures::future::pending::<()>().await;
                    }
                    Ok(Response::builder().status(200).body(body.into()).unwrap())
                }
            }
        });

        let url = "https://coalesce.test/leader-drop-handoff.png";
        let follower_result = futures::executor::block_on(async {
            let mut leader = Box::pin(super::load_bytes(url, client.clone()));
            let mut follower = Box::pin(super::load_bytes(url, client.clone()));

            // Poll leader once so it registers as in-flight, then poll follower so it queues behind leader.
            assert!(leader.as_mut().now_or_never().is_none());
            assert!(follower.as_mut().now_or_never().is_none());
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            // Drop the leader; follower must wake, retry as leader, and succeed.
            drop(leader);
            follower.await
        });

        assert_eq!(
            follower_result.expect("follower must succeed after leader drop"),
            png
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn empty_200_ok_response_is_not_cached() {
        use gpui::http_client::{FakeHttpClient, HttpClient, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let png = vec![0x89, 0x50, 0x4e, 0x47, 1, 1, 1, 1];
        let calls = Arc::new(AtomicUsize::new(0));
        let client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let png = png.clone();
            let calls = calls.clone();
            move |_| {
                let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let body = png.clone();
                async move {
                    if attempt == 1 {
                        Ok(Response::builder()
                            .status(200)
                            .body(Vec::<u8>::new().into())
                            .unwrap())
                    } else {
                        Ok(Response::builder().status(200).body(body.into()).unwrap())
                    }
                }
            }
        });

        let url = "https://coalesce.test/empty-200-ok.png";
        let first = futures::executor::block_on(super::load_bytes(url, client.clone()))
            .expect("empty 200 returns empty bytes");
        assert!(first.is_empty());
        assert!(
            super::cached_bytes(url).is_none(),
            "0-byte 200 OK body must never be cached in IMAGE_BYTES"
        );

        let second = futures::executor::block_on(super::load_bytes(url, client))
            .expect("second attempt fetches valid bytes");
        assert_eq!(second, png);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn pathless_urls_canonicalize_and_coalesce_across_image_loader_and_shared_client() {
        use futures::AsyncReadExt;
        use gpui::http_client::{FakeHttpClient, HttpClient, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let png = vec![0x89, 0x50, 0x4e, 0x47, 7, 7, 7, 7];
        let calls = Arc::new(AtomicUsize::new(0));
        let client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let png = png.clone();
            let calls = calls.clone();
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                let body = png.clone();
                async move { Ok(Response::builder().status(200).body(body.into()).unwrap()) }
            }
        });

        let raw_url = "https://pathless-coalesce.test?id=42";
        let first = futures::executor::block_on(super::load_bytes(raw_url, client.clone()))
            .expect("load_bytes succeeded");
        assert_eq!(first, png);

        // `http::Request::get` normalizes pathless URLs to `https://pathless-coalesce.test/?id=42`.
        let shared = super::shared_http_client(client);
        let second = futures::executor::block_on(async {
            let mut resp = shared
                .get(raw_url, ().into(), true)
                .await
                .expect("shared client succeeded");
            let mut buf = Vec::new();
            resp.body_mut().read_to_end(&mut buf).await.unwrap();
            buf
        });
        assert_eq!(second, png);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "pathless URL must share cache key between image_loader and CoalescingImageHttpClient"
        );
    }

    #[test]
    fn shared_http_client_guards_against_double_wrapping_and_reuses_wrapper() {
        use futures::AsyncReadExt;
        use gpui::http_client::{FakeHttpClient, HttpClient, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let png = vec![0x89, 0x50, 0x4e, 0x47, 5, 5, 5, 5];
        let calls = Arc::new(AtomicUsize::new(0));
        let base: Arc<dyn HttpClient> = FakeHttpClient::create({
            let png = png.clone();
            let calls = calls.clone();
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                let body = png.clone();
                async move { Ok(Response::builder().status(200).body(body.into()).unwrap()) }
            }
        });

        let wrapped1 = super::shared_http_client(base.clone());
        let wrapped2 = super::shared_http_client(base);
        assert!(
            Arc::ptr_eq(&wrapped1, &wrapped2),
            "wrapping the same base client must reuse the cached wrapper"
        );

        let double_wrapped = super::shared_http_client(wrapped1.clone());
        assert!(
            Arc::ptr_eq(&wrapped1, &double_wrapped),
            "passing an already-wrapped client must return it unchanged instead of double-wrapping"
        );

        let body = futures::executor::block_on(async {
            let mut resp = double_wrapped
                .get("https://double-wrap-guard.test/a.png", ().into(), true)
                .await
                .expect("request through guarded wrapper must not deadlock");
            let mut buf = Vec::new();
            resp.body_mut().read_to_end(&mut buf).await.unwrap();
            buf
        });
        assert_eq!(body, png);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
