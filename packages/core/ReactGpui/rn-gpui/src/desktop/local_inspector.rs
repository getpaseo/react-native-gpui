//! On-demand localhost V8 CDP inspector server (`local-inspector` feature).
//!
//! Strictly off by default: zero background threads, sockets, discovery files,
//! or `V8Inspector` instances exist until the user starts the inspector via
//! `dev:toggleInspector` or launches with `RN_GPUI_INSPECTOR=1`.

/// Snapshot of the local inspector's runtime state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalInspectorStatus {
    pub running: bool,
    pub supported: bool,
    pub port: Option<u16>,
    pub ws_url: Option<String>,
    pub devtools_url: Option<String>,
    pub json_url: Option<String>,
    pub client_count: usize,
}

#[cfg(feature = "local-inspector")]
mod imp {
    use super::LocalInspectorStatus;
    use crate::desktop::app_dir;
    use crate::desktop::app_menu;
    use gpui::App;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::fs::{self, OpenOptions};
    use std::io::{self, Cursor, Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tungstenite::protocol::frame::coding::CloseCode;
    use tungstenite::protocol::CloseFrame;
    use tungstenite::{accept, Error as WsError, Message};

    const DEFAULT_PORT: u16 = 9229;
    const MAX_CONCURRENT_CONNECTIONS: usize = 32;
    const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
    const HEADER_TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
    const HTTP_READ_SLICE: Duration = Duration::from_millis(50);
    const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
    const WS_READ_TIMEOUT: Duration = Duration::from_millis(5);
    const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
    const WS_FAST_REPLY_WAIT: Duration = Duration::from_millis(2);

    /// Outbound message sent to one connected WebSocket client.
    enum OutboundMsg {
        Text(String),
        CloseGoingAway(&'static str),
    }

    /// Engine-side transport backing the localhost CDP server.
    pub(crate) trait InspectorBackend: Send + Sync + 'static {
        fn is_supported(&self) -> bool;
        fn connect(&self, client_id: u64) -> bool;
        fn send_message(&self, client_id: u64, utf8_json: &str);
        fn disconnect(&self, client_id: u64);
    }

    /// Production backend forwarding directly through `rn-gpui-sys` `cxx` FFI.
    struct CxxInspectorBackend;

    impl InspectorBackend for CxxInspectorBackend {
        fn is_supported(&self) -> bool {
            #[cfg(test)]
            {
                true
            }
            #[cfg(not(test))]
            {
                rn_gpui_sys::ffi::rn_gpui_cdp_inspector_supported()
            }
        }

        fn connect(&self, client_id: u64) -> bool {
            #[cfg(test)]
            {
                let _ = client_id;
                true
            }
            #[cfg(not(test))]
            {
                rn_gpui_sys::ffi::rn_gpui_cdp_inspector_connect(client_id)
            }
        }

        fn send_message(&self, client_id: u64, utf8_json: &str) {
            #[cfg(test)]
            {
                let _ = (client_id, utf8_json);
            }
            #[cfg(not(test))]
            {
                rn_gpui_sys::ffi::rn_gpui_cdp_inspector_send(client_id, utf8_json);
            }
        }

        fn disconnect(&self, client_id: u64) {
            #[cfg(test)]
            {
                let _ = client_id;
            }
            #[cfg(not(test))]
            {
                rn_gpui_sys::ffi::rn_gpui_cdp_inspector_disconnect(client_id);
            }
        }
    }

    /// Configuration for starting a `LocalInspectorServer` instance.
    #[derive(Clone, Debug)]
    pub(crate) struct LocalInspectorConfig {
        /// Explicit port to bind (`Some(0)` requests an ephemeral port).
        /// When `None`, binds `127.0.0.1:9229` and falls back to `127.0.0.1:0`.
        pub explicit_port: Option<u16>,
        /// Preferred default port when `explicit_port` is `None`.
        pub preferred_port: u16,
        pub app_id: String,
        pub app_name: String,
        pub discovery_path: Option<PathBuf>,
    }

    impl LocalInspectorConfig {
        fn for_app(explicit_port: Option<u16>, app_name: String) -> Self {
            let app_id = crate::desktop::snapshot_app_id();
            let discovery_path = discovery_file_path(&app_id);
            let env_port = explicit_port.or_else(parse_env_port);
            Self {
                explicit_port: env_port,
                preferred_port: DEFAULT_PORT,
                app_id,
                app_name,
                discovery_path,
            }
        }
    }

    struct ClientHub {
        clients: Mutex<HashMap<u64, mpsc::Sender<OutboundMsg>>>,
        active_streams: Mutex<HashMap<u64, TcpStream>>,
        next_client_id: AtomicU64,
        next_stream_id: AtomicU64,
    }

    impl ClientHub {
        fn new() -> Self {
            Self {
                clients: Mutex::new(HashMap::new()),
                active_streams: Mutex::new(HashMap::new()),
                next_client_id: AtomicU64::new(1),
                next_stream_id: AtomicU64::new(1),
            }
        }

        fn register_stream(&self, stream: &TcpStream) -> Option<u64> {
            let cloned = stream.try_clone().ok()?;
            let id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
            self.active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, cloned);
            Some(id)
        }

        fn unregister_stream(&self, stream_id: u64) {
            self.active_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&stream_id);
        }

        fn shutdown_all_streams(&self) {
            let streams: Vec<TcpStream> = {
                let mut map = self
                    .active_streams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.drain().map(|(_, s)| s).collect()
            };
            for stream in streams {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }

        fn allocate_client(&self) -> (u64, mpsc::Receiver<OutboundMsg>) {
            let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel();
            self.clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, tx);
            (id, rx)
        }

        fn remove_client(&self, client_id: u64) {
            self.clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&client_id);
        }

        fn deliver_message(&self, client_id: u64, json: String) {
            let tx = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&client_id)
                .cloned();
            if let Some(tx) = tx {
                let _ = tx.send(OutboundMsg::Text(json));
            }
        }

        fn detach_client(&self, client_id: u64, reason: &'static str) {
            let tx = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&client_id);
            if let Some(tx) = tx {
                let _ = tx.send(OutboundMsg::CloseGoingAway(reason));
            }
        }

        fn close_all(&self, reason: &'static str) {
            let senders: Vec<mpsc::Sender<OutboundMsg>> = {
                let mut map = self
                    .clients
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.drain().map(|(_, tx)| tx).collect()
            };
            for tx in senders {
                let _ = tx.send(OutboundMsg::CloseGoingAway(reason));
            }
        }

        fn client_count(&self) -> usize {
            self.clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
        }
    }

    /// Running loopback HTTP + WebSocket CDP server instance.
    pub(crate) struct LocalInspectorServer {
        pid: u32,
        port: u16,
        #[cfg_attr(not(test), allow(dead_code))]
        uuid: String,
        ws_url: String,
        devtools_url: String,
        json_url: String,
        discovery_path: Option<PathBuf>,
        stop_flag: Arc<AtomicBool>,
        hub: Arc<ClientHub>,
        client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
        accept_thread: Option<JoinHandle<()>>,
    }

    impl LocalInspectorServer {
        pub(crate) fn start(
            config: LocalInspectorConfig,
            backend: Arc<dyn InspectorBackend>,
        ) -> Result<Self, String> {
            let listener = bind_loopback(config.explicit_port, config.preferred_port)?;
            let addr = listener
                .local_addr()
                .map_err(|err| format!("local inspector failed to read bound addr: {err}"))?;
            let pid = std::process::id();
            let port = addr.port();
            let uuid = generate_uuid_v4()?;
            let ws_url = format!("ws://127.0.0.1:{port}/ws/{uuid}");
            let devtools_url =
                format!("devtools://devtools/bundled/inspector.html?ws=127.0.0.1:{port}/ws/{uuid}");
            let json_url = format!("http://127.0.0.1:{port}/json/list");

            if let Some(ref path) = config.discovery_path {
                write_discovery_file(path, pid, port, &ws_url, &devtools_url, &json_url)?;
            }

            let stop_flag = Arc::new(AtomicBool::new(false));
            let hub = Arc::new(ClientHub::new());
            let client_threads = Arc::new(Mutex::new(Vec::new()));
            let active_connections = Arc::new(AtomicUsize::new(0));

            let server_ctx = Arc::new(ServerContext {
                port,
                uuid: uuid.clone(),
                app_id: config.app_id,
                app_name: config.app_name,
                ws_url: ws_url.clone(),
                devtools_url: devtools_url.clone(),
                stop_flag: Arc::clone(&stop_flag),
                hub: Arc::clone(&hub),
                backend,
                active_connections,
                client_threads: Arc::clone(&client_threads),
            });

            let accept_thread = thread::Builder::new()
                .name("rn-gpui-local-inspector".to_string())
                .spawn(move || accept_loop(listener, server_ctx))
                .map_err(|err| format!("failed to spawn local inspector thread: {err}"))?;

            Ok(Self {
                pid,
                port,
                uuid,
                ws_url,
                devtools_url,
                json_url,
                discovery_path: config.discovery_path,
                stop_flag,
                hub,
                client_threads,
                accept_thread: Some(accept_thread),
            })
        }

        pub(crate) fn port(&self) -> u16 {
            self.port
        }

        #[cfg(test)]
        pub(crate) fn uuid(&self) -> &str {
            &self.uuid
        }

        pub(crate) fn ws_url(&self) -> &str {
            &self.ws_url
        }

        pub(crate) fn devtools_url(&self) -> &str {
            &self.devtools_url
        }

        pub(crate) fn json_url(&self) -> &str {
            &self.json_url
        }

        pub(crate) fn client_count(&self) -> usize {
            self.hub.client_count()
        }

        pub(crate) fn deliver_message(&self, client_id: u64, json: String) {
            self.hub.deliver_message(client_id, json);
        }

        pub(crate) fn detach_client(&self, client_id: u64) {
            self.hub.detach_client(client_id, "runtime reloaded");
        }

        /// Non-blocking shutdown trigger: closes listener wakeup, notifies all
        /// WS clients, shuts down all active client sockets so blocked reads or
        /// writes unblock immediately, and deletes `inspector.json` if owned by
        /// this server.
        pub(crate) fn initiate_shutdown(&mut self) {
            if !self.stop_flag.swap(true, Ordering::AcqRel) {
                self.hub.close_all("inspector stopped");
                self.hub.shutdown_all_streams();
                // Wake the blocking `TcpListener::accept()` immediately.
                let _ = TcpStream::connect_timeout(
                    &SocketAddr::from(([127, 0, 0, 1], self.port)),
                    Duration::from_millis(100),
                );
            }
            if let Some(ref path) = self.discovery_path {
                remove_discovery_file_if_owned(path, self.pid, self.port);
            }
        }

        /// Joins the accept thread and all active client threads after
        /// `initiate_shutdown()`.
        pub(crate) fn join_threads(&mut self) {
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
            let handles: Vec<JoinHandle<()>> = {
                let mut guard = self
                    .client_threads
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            for handle in handles {
                let _ = handle.join();
            }
        }

        pub(crate) fn stop(mut self) {
            self.initiate_shutdown();
            self.join_threads();
        }
    }

    impl Drop for LocalInspectorServer {
        fn drop(&mut self) {
            self.initiate_shutdown();
            self.join_threads();
        }
    }

    struct ServerContext {
        port: u16,
        uuid: String,
        app_id: String,
        app_name: String,
        ws_url: String,
        devtools_url: String,
        stop_flag: Arc<AtomicBool>,
        hub: Arc<ClientHub>,
        backend: Arc<dyn InspectorBackend>,
        active_connections: Arc<AtomicUsize>,
        client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    struct ConnectionGuard {
        active_connections: Arc<AtomicUsize>,
        hub: Arc<ClientHub>,
        stream_id: Option<u64>,
    }

    impl Drop for ConnectionGuard {
        fn drop(&mut self) {
            if let Some(id) = self.stream_id.take() {
                self.hub.unregister_stream(id);
            }
            self.active_connections.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn bind_loopback(
        explicit_port: Option<u16>,
        preferred_port: u16,
    ) -> Result<TcpListener, String> {
        if let Some(port) = explicit_port {
            return TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).map_err(|err| {
                format!("failed to bind local inspector on 127.0.0.1:{port}: {err}")
            });
        }
        match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], preferred_port))) {
            Ok(listener) => Ok(listener),
            Err(_) => TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).map_err(|err| {
                format!("failed to bind local inspector on loopback ephemeral port: {err}")
            }),
        }
    }

    fn accept_loop(listener: TcpListener, ctx: Arc<ServerContext>) {
        for incoming in listener.incoming() {
            if ctx.stop_flag.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = incoming else {
                if ctx.stop_flag.load(Ordering::Acquire) {
                    break;
                }
                continue;
            };
            let _ = stream.set_nodelay(true);

            // Enforce bounded concurrent connections before spawning a thread.
            let prev = ctx.active_connections.fetch_add(1, Ordering::AcqRel);
            if prev >= MAX_CONCURRENT_CONNECTIONS {
                ctx.active_connections.fetch_sub(1, Ordering::AcqRel);
                write_http_response(
                    &mut stream,
                    "503 Service Unavailable",
                    "text/plain; charset=utf-8",
                    "Too many concurrent connections\n",
                );
                continue;
            }

            let stream_id = ctx.hub.register_stream(&stream);
            let conn_ctx = Arc::clone(&ctx);
            let handle = thread::Builder::new()
                .name("rn-gpui-inspector-client".to_string())
                .spawn(move || {
                    let _guard = ConnectionGuard {
                        active_connections: Arc::clone(&conn_ctx.active_connections),
                        hub: Arc::clone(&conn_ctx.hub),
                        stream_id,
                    };
                    handle_connection(stream, conn_ctx);
                });
            match handle {
                Ok(handle) => {
                    let mut threads = ctx
                        .client_threads
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    threads.retain(|h| !h.is_finished());
                    threads.push(handle);
                }
                Err(_) => {
                    if let Some(id) = stream_id {
                        ctx.hub.unregister_stream(id);
                    }
                    ctx.active_connections.fetch_sub(1, Ordering::AcqRel);
                }
            }
        }
    }

    struct ParsedRequest {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        raw_bytes: Vec<u8>,
    }

    impl ParsedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        /// Returns `Ok(None)` if absent, `Ok(Some(v))` if present once, or
        /// `Err(())` if duplicated (RFC 9110 §7.2 / header-smuggling defense).
        fn single_header(&self, name: &str) -> Result<Option<&str>, ()> {
            let mut found: Option<&str> = None;
            for (k, v) in &self.headers {
                if k.eq_ignore_ascii_case(name) {
                    if found.is_some() {
                        return Err(());
                    }
                    found = Some(v.as_str());
                }
            }
            Ok(found)
        }
    }

    fn read_http_request(
        stream: &mut TcpStream,
        stop_flag: &AtomicBool,
    ) -> io::Result<Option<ParsedRequest>> {
        let deadline = Instant::now() + HEADER_TOTAL_TIMEOUT;
        let mut raw = Vec::with_capacity(1024);
        let mut buf = [0u8; 1024];
        let header_end = loop {
            if stop_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            if let Some(pos) = find_header_end(&raw) {
                break pos;
            }
            if raw.len() >= MAX_HTTP_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP headers exceed maximum size",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP header read deadline exceeded",
                ));
            }
            // Cap each blocking read slice so Windows (where `shutdown(SD_BOTH)`
            // on a cloned socket does not always abort an in-flight `recv`) still
            // observes `stop_flag` promptly without waiting the full header timeout.
            let _ = stream.set_read_timeout(Some(remaining.min(HTTP_READ_SLICE)));
            let n = match stream.read(&mut buf) {
                Ok(0) => return Ok(None),
                Ok(n) => n,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            raw.extend_from_slice(&buf[..n]);
        };

        let header_text = std::str::from_utf8(&raw[..header_end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP headers"))?;
        let mut lines = header_text.split("\r\n");
        let Some(request_line) = lines.next() else {
            return Ok(None);
        };
        let mut parts = request_line.split_whitespace();
        let (Some(method), Some(target), Some(version)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed HTTP request line",
            ));
        };
        if !version.starts_with("HTTP/1.") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported HTTP version",
            ));
        }

        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_string(), value.trim().to_string()));
            }
        }

        Ok(Some(ParsedRequest {
            method: method.to_string(),
            target: target.to_string(),
            headers,
            raw_bytes: raw,
        }))
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|idx| idx + 4)
    }

    /// Single security gate for DNS rebinding defense: `Host` must match
    /// `127.0.0.1:<port>` or `localhost:<port>`.
    fn is_allowed_host(host: Option<&str>, port: u16) -> bool {
        let Some(host) = host else {
            return false;
        };
        let expected_ip = format!("127.0.0.1:{port}");
        let expected_localhost = format!("localhost:{port}");
        host.eq_ignore_ascii_case(&expected_ip) || host.eq_ignore_ascii_case(&expected_localhost)
    }

    /// Single security gate for CSWSH defense on WebSocket upgrades:
    /// - Absent `Origin` is allowed (CLI agents, Node, curl, Playwright).
    /// - `devtools://` and `chrome://` are allowed.
    /// - `http:`, `https:`, `chrome-extension:`, `null`, `file:`, and any other
    ///   origin are rejected.
    fn is_allowed_ws_origin(origin: Option<&str>) -> bool {
        let Some(origin) = origin else {
            return true;
        };
        let lower = origin.trim().to_ascii_lowercase();
        lower.starts_with("devtools://") || lower.starts_with("chrome://")
    }

    fn write_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
        let _ = stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));
        let response = format!(
            "HTTP/1.1 {status}\r\n\
             Content-Type: {content_type}\r\n\
             Content-Length: {}\r\n\
             Cache-Control: no-store\r\n\
             Connection: close\r\n\
             \r\n\
             {body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    struct PrefixedStream {
        prefix: Cursor<Vec<u8>>,
        stream: TcpStream,
    }

    impl Read for PrefixedStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.prefix.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            self.stream.read(buf)
        }
    }

    impl Write for PrefixedStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.stream.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }

    fn handle_connection(mut stream: TcpStream, ctx: Arc<ServerContext>) {
        if ctx.stop_flag.load(Ordering::Acquire) {
            return;
        }
        let req = match read_http_request(&mut stream, &ctx.stop_flag) {
            Ok(Some(req)) => req,
            Ok(None) => return,
            Err(_) => {
                if !ctx.stop_flag.load(Ordering::Acquire) {
                    write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "text/plain; charset=utf-8",
                        "Bad Request\n",
                    );
                }
                return;
            }
        };

        // Single-boundary DNS rebinding & duplicate-Host gate applied to EVERY
        // HTTP & WS request.
        let host = match req.single_header("Host") {
            Ok(host) => host,
            Err(()) => {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "Duplicate Host header\n",
                );
                return;
            }
        };
        if !is_allowed_host(host, ctx.port) {
            write_http_response(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                "Forbidden host\n",
            );
            return;
        }

        if !req.method.eq_ignore_ascii_case("GET") {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                "Method Not Allowed\n",
            );
            return;
        }

        match req.target.as_str() {
            "/json" | "/json/list" => {
                let title = if ctx.app_name.is_empty() {
                    "React Native GPUI".to_string()
                } else {
                    format!("{} (GPUI)", ctx.app_name)
                };
                let url = if ctx.app_id.is_empty() {
                    "file:///react-native-gpui".to_string()
                } else {
                    format!("file:///{}", ctx.app_id)
                };
                let payload = json!([{
                    "description": "react-native-gpui V8 runtime",
                    "devtoolsFrontendUrl": ctx.devtools_url,
                    "id": ctx.uuid,
                    "title": title,
                    "type": "node",
                    "url": url,
                    "webSocketDebuggerUrl": ctx.ws_url,
                }]);
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &payload.to_string(),
                );
            }
            "/json/version" => {
                let browser = if ctx.app_name.is_empty() {
                    "react-native-gpui".to_string()
                } else {
                    format!("react-native-gpui/{}", ctx.app_name)
                };
                let payload = json!({
                    "Browser": browser,
                    "Protocol-Version": "1.3",
                });
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    &payload.to_string(),
                );
            }
            path if path == format!("/ws/{}", ctx.uuid) => {
                let origin = match req.single_header("Origin") {
                    Ok(origin) => origin,
                    Err(()) => {
                        write_http_response(
                            &mut stream,
                            "403 Forbidden",
                            "text/plain; charset=utf-8",
                            "Duplicate Origin header\n",
                        );
                        return;
                    }
                };
                if !is_allowed_ws_origin(origin) {
                    write_http_response(
                        &mut stream,
                        "403 Forbidden",
                        "text/plain; charset=utf-8",
                        "Forbidden origin\n",
                    );
                    return;
                }
                let is_ws_upgrade = req
                    .header("Upgrade")
                    .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
                if !is_ws_upgrade {
                    write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "text/plain; charset=utf-8",
                        "WebSocket upgrade required\n",
                    );
                    return;
                }
                serve_ws_client(stream, req.raw_bytes, ctx);
            }
            _ => {
                write_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    "Not Found\n",
                );
            }
        }
    }

    fn serve_ws_client(stream: TcpStream, raw_request: Vec<u8>, ctx: Arc<ServerContext>) {
        let _ = stream.set_write_timeout(Some(WS_WRITE_TIMEOUT));
        let prefixed = PrefixedStream {
            prefix: Cursor::new(raw_request),
            stream,
        };
        let mut ws = match accept(prefixed) {
            Ok(ws) => ws,
            Err(error) => {
                log::warn!("[desktop][inspector] websocket handshake failed: {error}");
                return;
            }
        };
        let _ = ws.get_ref().stream.set_read_timeout(Some(WS_READ_TIMEOUT));
        let _ = ws
            .get_ref()
            .stream
            .set_write_timeout(Some(WS_WRITE_TIMEOUT));

        // Register the outbound channel BEFORE connecting to C++ so early
        // messages or concurrent reload detachments can never be missed.
        let (client_id, rx) = ctx.hub.allocate_client();
        if !ctx.backend.connect(client_id) {
            ctx.hub.remove_client(client_id);
            let _ = ws.close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: "no active JS runtime".into(),
            }));
            let _ = ws.flush();
            return;
        }

        let mut close_reason: Option<&'static str> = None;

        'session: loop {
            if ctx.stop_flag.load(Ordering::Acquire) {
                close_reason = Some("inspector stopped");
                break;
            }

            // Drain any pending engine responses/events or detach signals.
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    OutboundMsg::Text(json) => {
                        if ws.send(Message::Text(json.into())).is_err() {
                            break 'session;
                        }
                    }
                    OutboundMsg::CloseGoingAway(reason) => {
                        close_reason = Some(reason);
                        break 'session;
                    }
                }
            }

            match ws.read() {
                Ok(Message::Text(text)) => {
                    ctx.backend.send_message(client_id, text.as_str());
                    // Give synchronous CDP commands a short window to reply
                    // immediately without waiting for the next read timeout.
                    match rx.recv_timeout(WS_FAST_REPLY_WAIT) {
                        Ok(OutboundMsg::Text(json)) => {
                            if ws.send(Message::Text(json.into())).is_err() {
                                break 'session;
                            }
                        }
                        Ok(OutboundMsg::CloseGoingAway(reason)) => {
                            close_reason = Some(reason);
                            break 'session;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break 'session,
                    }
                }
                Ok(Message::Ping(_)) => {
                    // `tungstenite::WebSocket::read()` already auto-queues the
                    // matching Pong frame; flush without sending a duplicate.
                    if ws.flush().is_err() {
                        break 'session;
                    }
                }
                Ok(Message::Close(_)) => break 'session,
                Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_)) => {}
                Err(WsError::Io(ref err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break 'session,
            }
        }

        ctx.hub.remove_client(client_id);
        ctx.backend.disconnect(client_id);

        if let Some(reason) = close_reason {
            let _ = ws.close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: reason.into(),
            }));
            let _ = ws.flush();
        }
    }

    fn parse_env_port() -> Option<u16> {
        std::env::var("RN_GPUI_INSPECTOR_PORT")
            .ok()
            .and_then(|raw| raw.trim().parse::<u16>().ok())
    }

    fn discovery_file_path(app_id: &str) -> Option<PathBuf> {
        app_dir::app_cache_dir(app_id)
            .or_else(|| Some(std::env::temp_dir().join("rn-gpui")))
            .map(|dir| dir.join("inspector.json"))
    }

    fn write_discovery_file(
        path: &Path,
        pid: u32,
        port: u16,
        ws_url: &str,
        devtools_url: &str,
        json_url: &str,
    ) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("discovery path has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;

        let payload = json!({
            "pid": pid,
            "port": port,
            "wsUrl": ws_url,
            "devtoolsUrl": devtools_url,
            "jsonUrl": json_url,
            "startedAt": now_rfc3339_utc(),
        });
        let content = format!(
            "{}\n",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );

        let nonce = generate_uuid_v4()?;
        let tmp_path = parent.join(format!(".inspector.json.{pid}.{nonce}.tmp"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let write_result = (|| -> Result<(), String> {
            let mut file = opts
                .open(&tmp_path)
                .map_err(|err| format!("failed to create {}: {err}", tmp_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
                    .map_err(|err| format!("failed to chmod {}: {err}", tmp_path.display()))?;
            }
            file.write_all(content.as_bytes())
                .map_err(|err| format!("failed to write {}: {err}", tmp_path.display()))?;
            file.flush()
                .map_err(|err| format!("failed to flush {}: {err}", tmp_path.display()))?;
            let _ = file.sync_data();
            drop(file);

            match fs::rename(&tmp_path, path) {
                Ok(()) => Ok(()),
                #[cfg(windows)]
                Err(_) => {
                    let _ = fs::remove_file(path);
                    fs::rename(&tmp_path, path)
                        .map_err(|err| format!("failed to rename {}: {err}", path.display()))
                }
                #[cfg(not(windows))]
                Err(err) => Err(format!("failed to rename {}: {err}", path.display())),
            }
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }

    fn remove_discovery_file_if_owned(path: &Path, expected_pid: u32, expected_port: u16) {
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let pid_matches =
            parsed.get("pid").and_then(Value::as_u64) == Some(u64::from(expected_pid));
        let port_matches =
            parsed.get("port").and_then(Value::as_u64) == Some(u64::from(expected_port));
        if pid_matches && port_matches {
            let _ = fs::remove_file(path);
        }
    }

    fn generate_uuid_v4() -> Result<String, String> {
        let mut bytes = [0u8; 16];
        fill_random_bytes(&mut bytes)?;
        // Set RFC 4122 version 4 and variant 10xx bits.
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Ok(format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15],
        ))
    }

    #[cfg(unix)]
    fn fill_random_bytes(dest: &mut [u8]) -> Result<(), String> {
        let mut file = fs::File::open("/dev/urandom")
            .map_err(|err| format!("failed to open /dev/urandom: {err}"))?;
        file.read_exact(dest)
            .map_err(|err| format!("failed to read /dev/urandom: {err}"))
    }

    #[cfg(windows)]
    fn fill_random_bytes(dest: &mut [u8]) -> Result<(), String> {
        #[link(name = "advapi32")]
        extern "system" {
            fn SystemFunction036(buffer: *mut u8, length: u32) -> u8;
        }
        // SAFETY: `dest` is a valid mutable byte slice of length `dest.len()`.
        let ok = unsafe { SystemFunction036(dest.as_mut_ptr(), dest.len() as u32) };
        if ok == 0 {
            return Err("RtlGenRandom failed".to_string());
        }
        Ok(())
    }

    fn now_rfc3339_utc() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        let hour = rem / 3_600;
        let minute = (rem % 3_600) / 60;
        let second = rem % 60;

        // Howard Hinnant's civil-from-days algorithm (exact UTC Gregorian date).
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + i64::from(month <= 2);

        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    }

    // --- App-level controller ------------------------------------------------

    static SERVER: Mutex<Option<LocalInspectorServer>> = Mutex::new(None);
    static HANDLERS_INSTALLED: OnceLock<()> = OnceLock::new();

    fn install_ffi_handlers() {
        HANDLERS_INSTALLED.get_or_init(|| {
            let _ = rn_gpui_sys::CDP_MESSAGE_HANDLER.set(Box::new(|client_id, json| {
                let guard = SERVER
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(server) = guard.as_ref() {
                    server.deliver_message(client_id, json);
                }
            }));
            let _ = rn_gpui_sys::CDP_DETACHED_HANDLER.set(Box::new(|client_id| {
                let guard = SERVER
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(server) = guard.as_ref() {
                    server.detach_client(client_id);
                }
            }));
        });
    }

    pub fn is_supported() -> bool {
        CxxInspectorBackend.is_supported()
    }

    pub fn running_port() -> Option<u16> {
        SERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(LocalInspectorServer::port)
    }

    pub fn status() -> LocalInspectorStatus {
        let supported = is_supported();
        let guard = SERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(server) => LocalInspectorStatus {
                running: true,
                supported,
                port: Some(server.port()),
                ws_url: Some(server.ws_url().to_string()),
                devtools_url: Some(server.devtools_url().to_string()),
                json_url: Some(server.json_url().to_string()),
                client_count: server.client_count(),
            },
            None => LocalInspectorStatus {
                running: false,
                supported,
                port: None,
                ws_url: None,
                devtools_url: None,
                json_url: None,
                client_count: 0,
            },
        }
    }

    pub fn start(cx: &mut App, explicit_port: Option<u16>) -> Result<LocalInspectorStatus, String> {
        if !is_supported() {
            return Err("active JS engine does not support direct CDP inspection".to_string());
        }
        install_ffi_handlers();
        let app_name = cx
            .try_global::<app_menu::AppMenuGlobal>()
            .map(|menu| menu.0.app_name.clone())
            .unwrap_or_else(|| "React Native GPUI".to_string());

        {
            let mut guard = SERVER
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_none() {
                let config = LocalInspectorConfig::for_app(explicit_port, app_name);
                let server = LocalInspectorServer::start(config, Arc::new(CxxInspectorBackend))?;
                eprintln!(
                    "[desktop][inspector] JS Inspector (CDP) listening on 127.0.0.1:{}\n  ws:       {}\n  devtools: {}\n  json:     {}",
                    server.port(),
                    server.ws_url(),
                    server.devtools_url(),
                    server.json_url(),
                );
                *guard = Some(server);
            }
        }
        let current = status();
        app_menu::sync_local_inspector_items(cx, current.port, current.supported);
        Ok(current)
    }

    pub fn stop(cx: &mut App) -> LocalInspectorStatus {
        let server = SERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut server) = server {
            // Immediately close sockets and remove `inspector.json`, then join
            // worker threads off the GPUI main thread so interactive stop never
            // blocks UI responsiveness.
            server.initiate_shutdown();
            let _ = thread::Builder::new()
                .name("rn-gpui-inspector-stop".to_string())
                .spawn(move || server.join_threads());
        }
        let current = status();
        app_menu::sync_local_inspector_items(cx, current.port, current.supported);
        current
    }

    pub fn toggle(cx: &mut App) {
        if running_port().is_some() {
            stop(cx);
        } else if let Err(error) = start(cx, None) {
            log::error!("[desktop][inspector] failed to start: {error}");
            app_menu::sync_local_inspector_items(cx, None, is_supported());
        }
    }

    pub fn copy_url_to_clipboard(cx: &mut App) -> bool {
        let url = {
            let guard = SERVER
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_ref()
                .map(|server| server.devtools_url().to_string())
        };
        let Some(url) = url else {
            return false;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(url));
        true
    }

    pub fn maybe_start_from_env(cx: &mut App) {
        let enabled = std::env::var("RN_GPUI_INSPECTOR")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
        if !enabled {
            return;
        }
        if let Err(error) = start(cx, None) {
            log::error!("[desktop][inspector] RN_GPUI_INSPECTOR startup failed: {error}");
        }
    }

    pub fn shutdown() {
        let server = SERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(server) = server {
            server.stop();
        }
    }

    /// JSON helper for menu / future TurboModule callers.
    #[allow(dead_code)]
    pub fn status_json() -> Value {
        let s = status();
        json!({
            "running": s.running,
            "supported": s.supported,
            "port": s.port,
            "wsUrl": s.ws_url,
            "devtoolsUrl": s.devtools_url,
            "jsonUrl": s.json_url,
            "clientCount": s.client_count,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tungstenite::client::IntoClientRequest;
        use tungstenite::http::HeaderValue;

        struct FakeBackend {
            connected: Mutex<Vec<u64>>,
            disconnected: Mutex<Vec<u64>>,
            received: Mutex<Vec<(u64, String)>>,
            on_message: Mutex<Option<Box<dyn Fn(u64, &str) + Send + Sync>>>,
        }

        impl FakeBackend {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    connected: Mutex::new(Vec::new()),
                    disconnected: Mutex::new(Vec::new()),
                    received: Mutex::new(Vec::new()),
                    on_message: Mutex::new(None),
                })
            }

            fn set_responder(&self, f: impl Fn(u64, &str) + Send + Sync + 'static) {
                *self.on_message.lock().unwrap() = Some(Box::new(f));
            }
        }

        impl InspectorBackend for FakeBackend {
            fn is_supported(&self) -> bool {
                true
            }

            fn connect(&self, client_id: u64) -> bool {
                self.connected.lock().unwrap().push(client_id);
                true
            }

            fn send_message(&self, client_id: u64, utf8_json: &str) {
                self.received
                    .lock()
                    .unwrap()
                    .push((client_id, utf8_json.to_string()));
                if let Some(cb) = self.on_message.lock().unwrap().as_ref() {
                    cb(client_id, utf8_json);
                }
            }

            fn disconnect(&self, client_id: u64) {
                self.disconnected.lock().unwrap().push(client_id);
            }
        }

        fn temp_discovery_path(tag: &str) -> PathBuf {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            std::env::temp_dir()
                .join(format!("rn-gpui-inspector-test-{tag}-{unique}"))
                .join("inspector.json")
        }

        fn raw_http(port: u16, request: &str) -> String {
            let mut stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
                .expect("connect to local inspector");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            stream.flush().unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response
        }

        fn split_http(response: &str) -> (&str, &str) {
            response.split_once("\r\n\r\n").unwrap_or((response, ""))
        }

        fn start_test_server(
            tag: &str,
            backend: Arc<dyn InspectorBackend>,
        ) -> (LocalInspectorServer, PathBuf) {
            let discovery = temp_discovery_path(tag);
            let config = LocalInspectorConfig {
                explicit_port: Some(0),
                preferred_port: 0,
                app_id: "sh.paseo.gpui.test".to_string(),
                app_name: "Paseo Test".to_string(),
                discovery_path: Some(discovery.clone()),
            };
            let server = LocalInspectorServer::start(config, backend).expect("start server");
            (server, discovery)
        }

        #[test]
        fn rejects_dns_rebinding_duplicate_hosts_and_omits_cors_headers() {
            let backend = FakeBackend::new();
            let (server, discovery) = start_test_server("dns-rebind", backend);
            let port = server.port();

            // Foreign host (DNS rebinding) -> 403
            let foreign = raw_http(
                port,
                &format!("GET /json/list HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
            );
            assert!(foreign.starts_with("HTTP/1.1 403 "), "got: {foreign}");

            // Wrong port in Host header -> 403
            let wrong_port = raw_http(port, "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:1\r\n\r\n");
            assert!(wrong_port.starts_with("HTTP/1.1 403 "), "got: {wrong_port}");

            // Missing Host header -> 403
            let missing_host = raw_http(port, "GET /json/list HTTP/1.1\r\n\r\n");
            assert!(
                missing_host.starts_with("HTTP/1.1 403 "),
                "got: {missing_host}"
            );

            // Duplicate Host headers -> 400
            let dup_host = raw_http(
                port,
                &format!(
                    "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: evil.example:{port}\r\n\r\n"
                ),
            );
            assert!(dup_host.starts_with("HTTP/1.1 400 "), "got: {dup_host}");

            // Valid Host: 127.0.0.1:<port> and localhost:<port> -> 200 without CORS wildcard
            for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
                let resp = raw_http(
                    port,
                    &format!("GET /json/list HTTP/1.1\r\nHost: {host}\r\n\r\n"),
                );
                let (head, body) = split_http(&resp);
                assert!(head.starts_with("HTTP/1.1 200 OK"), "got: {head}");
                assert!(
                    !head
                        .to_ascii_lowercase()
                        .contains("access-control-allow-origin"),
                    "must never emit CORS headers: {head}"
                );
                let targets: Value = serde_json::from_str(body).expect("valid /json/list JSON");
                let arr = targets.as_array().expect("array");
                assert_eq!(arr.len(), 1);
                assert_eq!(arr[0]["id"], server.uuid());
                assert_eq!(arr[0]["webSocketDebuggerUrl"], server.ws_url());
                assert_eq!(arr[0]["devtoolsFrontendUrl"], server.devtools_url());
                assert_eq!(arr[0]["type"], "node");
            }

            // /json and /json/version
            let json_resp = raw_http(
                port,
                &format!("GET /json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
            );
            assert!(json_resp.starts_with("HTTP/1.1 200 OK"));
            let ver_resp = raw_http(
                port,
                &format!("GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
            );
            let (ver_head, ver_body) = split_http(&ver_resp);
            assert!(ver_head.starts_with("HTTP/1.1 200 OK"));
            assert!(!ver_head
                .to_ascii_lowercase()
                .contains("access-control-allow-origin"));
            let ver: Value = serde_json::from_str(ver_body).unwrap();
            assert_eq!(ver["Protocol-Version"], "1.3");
            assert_eq!(ver["Browser"], "react-native-gpui/Paseo Test");

            // Wrong WS UUID -> 404
            let wrong_ws = raw_http(
                port,
                &format!(
                    "GET /ws/00000000-0000-4000-8000-000000000000 HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                     Sec-WebSocket-Version: 13\r\n\r\n"
                ),
            );
            assert!(wrong_ws.starts_with("HTTP/1.1 404 "), "got: {wrong_ws}");

            server.stop();
            let _ = fs::remove_dir_all(discovery.parent().unwrap());
        }

        #[test]
        fn enforces_cswsh_origin_policy_and_rejects_duplicate_origin_on_ws_upgrade() {
            let backend = FakeBackend::new();
            let (server, discovery) = start_test_server("cswsh", backend);
            let port = server.port();
            let ws_path = format!("/ws/{}", server.uuid());

            // Disallowed origins: http:, https:, chrome-extension:, null, file: -> 403
            for bad_origin in [
                "http://evil.com",
                "https://evil.com",
                "HTTP://localhost:3000",
                "chrome-extension://abcdefghijklmnop",
                "null",
                "file:///etc/passwd",
            ] {
                let resp = raw_http(
                    port,
                    &format!(
                        "GET {ws_path} HTTP/1.1\r\n\
                         Host: 127.0.0.1:{port}\r\n\
                         Origin: {bad_origin}\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                         Sec-WebSocket-Version: 13\r\n\r\n"
                    ),
                );
                assert!(
                    resp.starts_with("HTTP/1.1 403 "),
                    "origin {bad_origin} must be rejected, got: {resp}"
                );
            }

            // Duplicate Origin headers -> 403
            let dup_origin = raw_http(
                port,
                &format!(
                    "GET {ws_path} HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Origin: devtools://devtools\r\n\
                     Origin: https://evil.com\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                     Sec-WebSocket-Version: 13\r\n\r\n"
                ),
            );
            assert!(
                dup_origin.starts_with("HTTP/1.1 403 "),
                "duplicate origin must be rejected, got: {dup_origin}"
            );

            // Allowed origins: absent, devtools://, chrome://
            for good_origin in [None, Some("devtools://devtools"), Some("chrome://inspect")] {
                let mut req = server.ws_url().into_client_request().unwrap();
                if let Some(origin) = good_origin {
                    req.headers_mut()
                        .insert("Origin", HeaderValue::from_str(origin).unwrap());
                }
                let (mut ws, resp) =
                    tungstenite::connect(req).expect("allowed origin must upgrade");
                assert_eq!(resp.status().as_u16(), 101);
                let _ = ws.close(None);
            }

            server.stop();
            let _ = fs::remove_dir_all(discovery.parent().unwrap());
        }

        #[test]
        fn discovery_file_permissions_cdp_roundtrip_reload_detach_and_stop_cleanup() {
            let backend = FakeBackend::new();
            let (server, discovery) = start_test_server(
                "lifecycle",
                Arc::clone(&backend) as Arc<dyn InspectorBackend>,
            );

            // 1. Discovery file exists with 0600 permissions and valid schema.
            assert!(discovery.exists());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&discovery).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "inspector.json must have 0600 permissions");
            }
            let disc: Value =
                serde_json::from_str(&fs::read_to_string(&discovery).unwrap()).unwrap();
            assert_eq!(disc["pid"], std::process::id());
            assert_eq!(disc["port"], server.port());
            assert_eq!(disc["wsUrl"], server.ws_url());
            assert_eq!(disc["devtoolsUrl"], server.devtools_url());
            assert_eq!(disc["jsonUrl"], server.json_url());
            assert!(disc["startedAt"].as_str().unwrap().ends_with('Z'));

            // 2. Full CDP roundtrip over WebSocket.
            let hub_for_reply = Arc::clone(&server.hub);
            backend.set_responder(move |client_id, msg| {
                hub_for_reply.deliver_message(client_id, format!(r#"{{"id":1,"echo":{msg}}}"#));
            });

            let (mut ws1, _) = tungstenite::connect(server.ws_url()).expect("ws1 connect");
            ws1.send(Message::Text(
                r#"{"id":1,"method":"Runtime.enable"}"#.into(),
            ))
            .unwrap();
            let reply = ws1.read().expect("read reply");
            match reply {
                Message::Text(text) => {
                    assert!(text.contains(r#""method":"Runtime.enable""#), "got: {text}");
                }
                other => panic!("expected text frame, got {other:?}"),
            }

            // 3. Reload detach closes ws1 with 1001 Going Away while keeping listener alive.
            let first_client_id = backend.connected.lock().unwrap()[0];
            server.detach_client(first_client_id);
            let close_msg = ws1.read().expect("read close frame");
            match close_msg {
                Message::Close(Some(frame)) => {
                    assert_eq!(frame.code, CloseCode::Away);
                }
                other => panic!("expected Close(1001 Away), got {other:?}"),
            }

            // A fresh client connects on the SAME port & UUID after reload!
            let (mut ws2, _) = tungstenite::connect(server.ws_url()).expect("ws2 reconnect");
            ws2.send(Message::Text(
                r#"{"id":2,"method":"Debugger.enable"}"#.into(),
            ))
            .unwrap();
            let reply2 = ws2.read().expect("read reply2");
            assert!(matches!(reply2, Message::Text(ref t) if t.contains("Debugger.enable")));
            let _ = ws2.close(None);

            // 4. Stopping the server removes inspector.json and closes the listener.
            let port = server.port();
            server.stop();
            assert!(
                !discovery.exists(),
                "inspector.json must be deleted on stop"
            );
            assert!(
                TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).is_err(),
                "listener socket must be closed after stop"
            );
            let _ = fs::remove_dir_all(discovery.parent().unwrap());
        }

        #[test]
        fn stop_unblocks_slowloris_client_promptly_and_preserves_newer_discovery_file() {
            let discovery = temp_discovery_path("slowloris-ownership");
            let cfg1 = LocalInspectorConfig {
                explicit_port: Some(0),
                preferred_port: 0,
                app_id: "sh.paseo.gpui.slow".to_string(),
                app_name: "Slow1".to_string(),
                discovery_path: Some(discovery.clone()),
            };
            let server1 = LocalInspectorServer::start(cfg1, FakeBackend::new()).unwrap();

            // Open a stalled slowloris TCP client sending an incomplete header.
            let mut stalled =
                TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], server1.port()))).unwrap();
            stalled.write_all(b"GET /json/list HTTP/1.1\r\n").unwrap();
            stalled.flush().unwrap();

            // Start a second server sharing the same discovery path (overwriting
            // inspector.json with server2's port).
            let cfg2 = LocalInspectorConfig {
                explicit_port: Some(0),
                preferred_port: 0,
                app_id: "sh.paseo.gpui.slow".to_string(),
                app_name: "Slow2".to_string(),
                discovery_path: Some(discovery.clone()),
            };
            let server2 = LocalInspectorServer::start(cfg2, FakeBackend::new()).unwrap();
            let server2_port = server2.port();

            // Stopping server1 must return quickly (<1s, NOT waiting 5s header
            // timeout) AND must NOT delete server2's inspector.json!
            let start = Instant::now();
            server1.stop();
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "server.stop() blocked on slowloris client for {:?}",
                start.elapsed()
            );
            drop(stalled);
            assert!(
                discovery.exists(),
                "stopping server1 must not remove server2's active inspector.json"
            );
            let disc: Value =
                serde_json::from_str(&fs::read_to_string(&discovery).unwrap()).unwrap();
            assert_eq!(disc["port"], server2_port);

            server2.stop();
            assert!(!discovery.exists());
            let _ = fs::remove_dir_all(discovery.parent().unwrap());
        }

        #[test]
        fn falls_back_to_ephemeral_port_when_preferred_port_is_occupied() {
            let occupied = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
            let occupied_port = occupied.local_addr().unwrap().port();
            let discovery = temp_discovery_path("fallback");
            let config = LocalInspectorConfig {
                explicit_port: None,
                preferred_port: occupied_port,
                app_id: "sh.paseo.gpui.fallback".to_string(),
                app_name: "Fallback".to_string(),
                discovery_path: Some(discovery.clone()),
            };
            let server =
                LocalInspectorServer::start(config, FakeBackend::new()).expect("fallback bind");
            assert_ne!(server.port(), occupied_port);
            assert!(server.port() > 0);
            server.stop();
            drop(occupied);
            let _ = fs::remove_dir_all(discovery.parent().unwrap());
        }

        #[gpui::test]
        fn menu_actions_toggle_inspector_update_items_and_copy_url(cx: &mut gpui::TestAppContext) {
            struct EmptyRoot;
            impl gpui::Render for EmptyRoot {
                fn render(
                    &mut self,
                    _window: &mut gpui::Window,
                    _cx: &mut gpui::Context<Self>,
                ) -> impl gpui::IntoElement {
                    gpui::div()
                }
            }

            let temp_root = std::env::temp_dir().join(format!(
                "rn-gpui-inspector-menu-test-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            // Keep test discovery files isolated and use an ephemeral port.
            std::env::set_var("RN_GPUI_APP_DATA_DIR", &temp_root);
            std::env::set_var("RN_GPUI_INSPECTOR_PORT", "0");

            // Open a real window so `schedule_rebuild` exercises the windowed
            // `window.refresh()` + `on_next_frame` rebuild path (P2-6).
            let _window = cx.add_window(|_window, _cx| EmptyRoot);

            cx.update(|cx| {
                crate::desktop::dev_menu::install(cx, true);
                app_menu::install(cx, "MenuTest", true);
                let menu = json!([
                    {
                        "type": "submenu",
                        "label": "Help",
                        "items": [
                            {
                                "type": "submenu",
                                "label": "Developer",
                                "items": [
                                    { "id": "dev:toggleInspector", "label": "Start JS Inspector (CDP)" },
                                    { "id": "dev:copyInspectorUrl", "label": "Copy Inspector URL", "enabled": false }
                                ]
                            }
                        ]
                    }
                ]);
                app_menu::set_application_menu(cx, Some(&menu)).unwrap();

                assert!(running_port().is_none());
                crate::desktop::dev_menu::perform(cx, crate::desktop::dev_menu::TOGGLE_INSPECTOR);
            });
            cx.run_until_parked();

            let port = running_port().expect("inspector should start");
            cx.update(|cx| {
                let model = app_menu::current_model(cx);
                let toggle_item = model
                    .find(crate::desktop::dev_menu::TOGGLE_INSPECTOR)
                    .expect("toggle item");
                assert_eq!(
                    toggle_item.label,
                    format!("Stop JS Inspector (127.0.0.1:{port})")
                );
                assert!(toggle_item.checked);
                assert!(toggle_item.enabled);

                let copy_item = model
                    .find(crate::desktop::dev_menu::COPY_INSPECTOR_URL)
                    .expect("copy item");
                assert!(copy_item.enabled);

                // GPUI menu bar entries (used on Linux) also reflect the live
                // state without needing any JS repaint.
                let entries = crate::desktop::gpui_menu::menu_bar_entries(cx);
                let help_items = entries
                    .iter()
                    .find(|(label, _)| label == "Help")
                    .map(|(_, items)| items)
                    .expect("Help menu bar entry");
                let dev_items = help_items
                    .iter()
                    .find_map(|node| match node {
                        crate::desktop::menu_model::MenuNode::Submenu(sub)
                            if sub.label == "Developer" =>
                        {
                            Some(&sub.items)
                        }
                        _ => None,
                    })
                    .expect("Developer submenu");
                let gpui_toggle = dev_items
                    .iter()
                    .find_map(|node| match node {
                        crate::desktop::menu_model::MenuNode::Item(item)
                            if item.id == crate::desktop::dev_menu::TOGGLE_INSPECTOR =>
                        {
                            Some(item)
                        }
                        _ => None,
                    })
                    .expect("gpui toggle item");
                assert_eq!(
                    gpui_toggle.label,
                    format!("Stop JS Inspector (127.0.0.1:{port})")
                );
                assert!(gpui_toggle.checked);

                // Copy URL writes devtools:// URL to clipboard.
                crate::desktop::dev_menu::perform(cx, crate::desktop::dev_menu::COPY_INSPECTOR_URL);
                let clip = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .expect("clipboard should contain inspector URL");
                assert!(
                    clip.starts_with(&format!(
                        "devtools://devtools/bundled/inspector.html?ws=127.0.0.1:{port}/ws/"
                    )),
                    "unexpected clipboard url: {clip}"
                );

                // Toggle off restores label, unchecks, and disables copy item.
                crate::desktop::dev_menu::perform(cx, crate::desktop::dev_menu::TOGGLE_INSPECTOR);
            });
            cx.run_until_parked();

            cx.update(|cx| {
                assert!(running_port().is_none());
                let model = app_menu::current_model(cx);
                let toggle_item = model
                    .find(crate::desktop::dev_menu::TOGGLE_INSPECTOR)
                    .unwrap();
                assert_eq!(toggle_item.label, "Start JS Inspector (CDP)");
                assert!(!toggle_item.checked);
                let copy_item = model
                    .find(crate::desktop::dev_menu::COPY_INSPECTOR_URL)
                    .unwrap();
                assert!(!copy_item.enabled);
            });

            shutdown();
            std::env::remove_var("RN_GPUI_INSPECTOR_PORT");
            std::env::remove_var("RN_GPUI_APP_DATA_DIR");
            let _ = fs::remove_dir_all(&temp_root);
        }
    }
}

#[cfg(not(feature = "local-inspector"))]
mod imp {
    use super::LocalInspectorStatus;
    use gpui::App;

    pub fn is_supported() -> bool {
        false
    }

    pub fn running_port() -> Option<u16> {
        None
    }

    pub fn status() -> LocalInspectorStatus {
        LocalInspectorStatus {
            running: false,
            supported: false,
            port: None,
            ws_url: None,
            devtools_url: None,
            json_url: None,
            client_count: 0,
        }
    }

    pub fn start(
        _cx: &mut App,
        _explicit_port: Option<u16>,
    ) -> Result<LocalInspectorStatus, String> {
        Err("local-inspector feature is not enabled in this build".to_string())
    }

    pub fn stop(_cx: &mut App) -> LocalInspectorStatus {
        status()
    }

    pub fn toggle(_cx: &mut App) {
        log::warn!("[desktop][inspector] local-inspector feature is not enabled in this build");
    }

    pub fn copy_url_to_clipboard(_cx: &mut App) -> bool {
        false
    }

    pub fn maybe_start_from_env(_cx: &mut App) {}

    pub fn shutdown() {}
}

pub use imp::*;
