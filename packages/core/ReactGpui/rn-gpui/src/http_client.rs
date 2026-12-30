//! GPUI's HTTP client, backed by React Native's C++ client.
//!
//! There used to be two complete stacks: curl and OpenSSL for React Native's
//! `fetch`, `XHR` and `WebSocket`, and a Rust one (reqwest, hyper, tokio, rustls,
//! ring) for the three places GPUI itself loads a URL — `img(url)`, remote fonts,
//! and remote vector images. Only the second was ours to remove, and it was most
//! of the binary's TLS code twice over.
//!
//! A request is issued through the cxx bridge, which runs it on the C++ client's
//! own thread and calls [`complete`] with the whole response. That is the shape
//! GPUI wants: its trait returns a future, resolved once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use futures::channel::oneshot;
use http_client::http::{HeaderValue, StatusCode};
use http_client::Url;
use http_client::{http, AsyncBody, HttpClient, Response};

/// The response a request resolved with.
struct Completed {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    error: String,
}

/// Requests waiting for their response, keyed by the id the bridge echoes back.
fn pending() -> &'static Mutex<HashMap<u64, oneshot::Sender<Completed>>> {
    static PENDING: OnceLock<Mutex<HashMap<u64, oneshot::Sender<Completed>>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_request_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Delivers a finished request to the future waiting for it.
///
/// Registered once, in [`install`]: the C++ bridge calls into `rn-gpui-sys`,
/// which forwards here. A handler rather than a plain function because the crate
/// that owns the futures is the one above the bridge.
fn complete(request_id: u64, status: i32, headers: String, body: Vec<u8>, error: String) {
    let Some(sender) = pending()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id)
    else {
        return;
    };
    let completed = Completed {
        status: u16::try_from(status).unwrap_or(0),
        headers: headers
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_string(), value.trim().to_string()))
            })
            .collect(),
        body,
        error,
    };
    // The receiver is gone only if the future was dropped, which is not an error.
    let _ = sender.send(completed);
}

/// Registers the completion handler. Called once, before the app starts.
pub fn install() {
    let _ = rn_gpui_sys::HTTP_COMPLETE_HANDLER.set(Box::new(complete));
}

/// GPUI's [`HttpClient`], implemented over React Native's client.
pub struct RnHttpClient;

impl Default for RnHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RnHttpClient {
    pub fn new() -> Self {
        install();
        Self
    }
}

impl HttpClient for RnHttpClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        request: http::Request<AsyncBody>,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        Box::pin(async move {
            let method = request.method().as_str().to_string();
            let uri = request.uri().to_string();
            let headers = request
                .headers()
                .iter()
                .map(|(name, value)| {
                    format!("{}: {}", name.as_str(), value.to_str().unwrap_or_default())
                })
                .collect::<Vec<_>>()
                .join("\n");

            // GPUI sends a body for POST; reading it here keeps the request
            // self-contained, because the future outlives the borrow.
            let mut body = Vec::new();
            {
                use futures::io::AsyncReadExt;
                let mut reader = request.into_body();
                reader.read_to_end(&mut body).await?;
            }
            let body = String::from_utf8_lossy(&body).into_owned();

            let (sender, receiver) = oneshot::channel();
            let request_id = next_request_id();
            pending()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(request_id, sender);

            struct PendingRequestGuard {
                request_id: u64,
                completed: bool,
            }
            impl Drop for PendingRequestGuard {
                fn drop(&mut self) {
                    if !self.completed {
                        pending()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&self.request_id);
                        rn_gpui_sys::ffi::rn_gpui_http_request_cancel(self.request_id);
                    }
                }
            }
            let mut guard = PendingRequestGuard {
                request_id,
                completed: false,
            };

            rn_gpui_sys::ffi::rn_gpui_http_request(request_id, &method, &uri, &headers, &body);

            let completed = receiver
                .await
                .map_err(|_| anyhow::anyhow!("the HTTP request was dropped"))?;
            guard.completed = true;
            if !completed.error.is_empty() {
                anyhow::bail!("{uri}: {}", completed.error);
            }

            let mut builder = http::Response::builder()
                .status(StatusCode::from_u16(completed.status).unwrap_or_default());
            for (name, value) in completed.headers {
                builder = builder.header(name, value);
            }
            Ok(builder.body(AsyncBody::from_bytes(completed.body.into()))?)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use futures::io::AsyncReadExt;

    use super::*;

    const COOKIES: [&str; 3] = ["first=alpha", "second=bravo", "third=charlie"];

    /// Sets three cookies on every response and echoes back the `Cookie` header
    /// the request carried.
    fn answer_with_cookies(mut stream: TcpStream) {
        let mut request = BufReader::new(&stream);
        let mut cookie = String::new();
        let mut line = String::new();
        while request.read_line(&mut line).expect("read the request") > 2 {
            if let Some(value) = line.strip_prefix("Cookie: ") {
                cookie = value.trim_end().to_string();
            }
            line.clear();
        }

        let set_cookies: String = COOKIES
            .iter()
            .map(|cookie| format!("Set-Cookie: {cookie}; Path=/\r\n"))
            .collect();
        let response = format!(
            "HTTP/1.1 200 OK\r\n{set_cookies}Content-Length: {}\r\nConnection: close\r\n\r\n{cookie}",
            cookie.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write the response");
    }

    /// Stops accepting and joins its threads when dropped.
    struct CookieServer {
        address: SocketAddr,
        stopping: Arc<AtomicBool>,
        acceptor: Option<JoinHandle<()>>,
    }

    impl CookieServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
            let address = listener.local_addr().expect("local address");
            let stopping = Arc::new(AtomicBool::new(false));
            let stop = stopping.clone();
            let acceptor = std::thread::spawn(move || {
                std::thread::scope(|scope| {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let stream = stream.expect("accept a connection");
                        scope.spawn(move || answer_with_cookies(stream));
                    }
                });
            });
            Self {
                address,
                stopping,
                acceptor: Some(acceptor),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/", self.address)
        }
    }

    impl Drop for CookieServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::SeqCst);
            // Wakes the acceptor, which is blocked waiting for a connection.
            let _ = TcpStream::connect(self.address);
            // A panic in the server has already failed the request it was answering.
            let _ = self.acceptor.take().map(JoinHandle::join);
        }
    }

    fn get(client: &RnHttpClient, url: &str) -> String {
        futures::executor::block_on(async {
            let request = http::Request::get(url)
                .body(AsyncBody::empty())
                .expect("build the request");
            let response = client.send(request).await.expect("send the request");
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = String::new();
            response
                .into_body()
                .read_to_string(&mut body)
                .await
                .expect("read the response");
            body
        })
    }

    #[test]
    fn concurrent_requests_share_the_cookie_jar() {
        install();
        // The default follows `http_proxy`, which would take the requests away
        // from the local server.
        let error = rn_gpui_sys::ffi::rn_gpui_network_configure("direct", "", "", "");
        assert_eq!(error, "");
        let server = CookieServer::start();
        let url = server.url();
        let client = RnHttpClient::new();
        get(&client, &url);

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let sent = get(&client, &url);
                        let mut cookies: Vec<&str> = sent.split("; ").collect();
                        cookies.sort_unstable();
                        assert_eq!(cookies, COOKIES);
                    }
                });
            }
        });
    }

    const BURST_REQUESTS: usize = 100;
    #[cfg(unix)]
    const LOW_FD_SOFT_LIMIT: u64 = 256;
    #[cfg(unix)]
    const MAX_PEAK_FD_DELTA: usize = 96;
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[cfg(unix)]
    fn count_open_fds() -> Option<usize> {
        #[cfg(target_os = "linux")]
        let dir = "/proc/self/fd";
        #[cfg(not(target_os = "linux"))]
        let dir = "/dev/fd";

        std::fs::read_dir(dir)
            .ok()
            .map(|entries| entries.count().saturating_sub(1))
    }

    fn serve_keepalive_png(
        mut stream: TcpStream,
        requests_served: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
        let Ok(reader_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(reader_stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let mut close_requested = false;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(n) if n <= 2 => break,
                    Ok(_) => {
                        if line.to_ascii_lowercase().starts_with("connection:")
                            && line.to_ascii_lowercase().contains("close")
                        {
                            close_requested = true;
                        }
                    }
                }
            }
            requests_served.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5));
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
                PNG_1X1.len(),
                if close_requested { "close" } else { "keep-alive" }
            );
            if stream.write_all(header.as_bytes()).is_err() || stream.write_all(PNG_1X1).is_err() {
                break;
            }
            if close_requested {
                break;
            }
        }
    }

    fn run_burst_under_low_fd_limit_in_process() {
        use std::sync::atomic::AtomicUsize;

        install();
        let error = rn_gpui_sys::ffi::rn_gpui_network_configure("direct", "", "", "");
        assert_eq!(error, "");

        #[cfg(unix)]
        {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `limit` is a valid writable `rlimit`.
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            let target = (LOW_FD_SOFT_LIMIT as libc::rlim_t).min(limit.rlim_max);
            if target < limit.rlim_cur {
                let lowered = libc::rlimit {
                    rlim_cur: target,
                    rlim_max: limit.rlim_max,
                };
                // SAFETY: lowers only soft limit within hard limit in this isolated child process.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        let address = listener.local_addr().expect("local_addr");
        let stopping = Arc::new(AtomicBool::new(false));
        let accepted_connections = Arc::new(AtomicUsize::new(0));
        let requests_served = Arc::new(AtomicUsize::new(0));

        let stop = stopping.clone();
        let accepted = accepted_connections.clone();
        let served = requests_served.clone();
        let open_streams: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let streams_for_accept = open_streams.clone();
        let acceptor = std::thread::spawn(move || {
            let mut workers = Vec::new();
            for incoming in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match incoming {
                    Ok(stream) => {
                        accepted.fetch_add(1, Ordering::SeqCst);
                        if let Ok(cloned) = stream.try_clone() {
                            streams_for_accept.lock().unwrap().push(cloned);
                        }
                        let served = served.clone();
                        workers.push(std::thread::spawn(move || {
                            serve_keepalive_png(stream, served);
                        }));
                    }
                    Err(_) => {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        let client = Arc::new(RnHttpClient::new());

        #[cfg(unix)]
        let baseline_fds = count_open_fds().unwrap_or(0);
        #[cfg(unix)]
        let peak_fds = Arc::new(AtomicUsize::new(baseline_fds));
        #[cfg(unix)]
        let stop_sampler = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let sampler = {
            let peak_fds = peak_fds.clone();
            let stop_sampler = stop_sampler.clone();
            std::thread::spawn(move || {
                while !stop_sampler.load(Ordering::Relaxed) {
                    if let Some(open) = count_open_fds() {
                        peak_fds.fetch_max(open, Ordering::Relaxed);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            })
        };

        let results: Vec<Result<Vec<u8>, String>> = futures::executor::block_on(async {
            let futs = (0..BURST_REQUESTS).map(|i| {
                let client = client.clone();
                let url = format!("http://{address}/img/{i}.png");
                async move {
                    let request = http::Request::get(&url)
                        .body(AsyncBody::empty())
                        .map_err(|e| e.to_string())?;
                    let response = client.send(request).await.map_err(|e| e.to_string())?;
                    if response.status() != StatusCode::OK {
                        return Err(format!("{url}: unexpected status {}", response.status()));
                    }
                    let mut body = Vec::new();
                    response
                        .into_body()
                        .read_to_end(&mut body)
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok(body)
                }
            });
            futures::future::join_all(futs).await
        });

        #[cfg(unix)]
        {
            stop_sampler.store(true, Ordering::Relaxed);
            let _ = sampler.join();
        }
        stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(address);
        for stream in open_streams.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let _ = acceptor.join();

        let mut failures = Vec::new();
        for (i, result) in results.iter().enumerate() {
            match result {
                Ok(bytes) if bytes.as_slice() == PNG_1X1 => {}
                Ok(bytes) => failures.push(format!("req {i}: unexpected body len {}", bytes.len())),
                Err(err) => failures.push(format!("req {i}: {err}")),
            }
        }
        assert!(
            failures.is_empty(),
            "expected {BURST_REQUESTS}/{BURST_REQUESTS} burst requests to succeed under low FD limit, {} failed (first 5: {:?})",
            failures.len(),
            &failures[..failures.len().min(5)]
        );
        assert_eq!(requests_served.load(Ordering::SeqCst), BURST_REQUESTS);

        let connections = accepted_connections.load(Ordering::SeqCst);
        assert!(
            connections <= 24,
            "expected pooled HTTP connections across {BURST_REQUESTS} requests, but server accepted {connections}"
        );

        #[cfg(unix)]
        {
            let peak = peak_fds.load(Ordering::Relaxed);
            let delta = peak.saturating_sub(baseline_fds);
            eprintln!(
                "[burst-test] 100/100 ok; baseline_fds={baseline_fds}, peak_fds={peak}, delta={delta}, connections={connections}"
            );
            assert!(
                delta <= MAX_PEAK_FD_DELTA,
                "peak FD delta {delta} exceeded budget {MAX_PEAK_FD_DELTA} (baseline={baseline_fds}, peak={peak})"
            );
        }
    }

    #[test]
    fn burst_100_concurrent_http_fetches_succeed_under_low_fd_limit() {
        if std::env::var_os("RN_GPUI_HTTP_BURST_CHILD").is_some() {
            run_burst_under_low_fd_limit_in_process();
            return;
        }
        let exe = std::env::current_exe().expect("current test binary path");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("http_client::tests::burst_100_concurrent_http_fetches_succeed_under_low_fd_limit")
            .arg("--nocapture")
            .env("RN_GPUI_HTTP_BURST_CHILD", "1")
            .output()
            .expect("spawn isolated burst test child process");
        if !output.status.success() {
            panic!(
                "isolated burst test failed ({}):\nstdout:\n{}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    #[test]
    fn cross_host_request_is_not_starved_by_24_stalled_requests_to_another_host() {
        install();
        let error = rn_gpui_sys::ffi::rn_gpui_network_configure("direct", "", "", "");
        assert_eq!(error, "");

        let listener_a = TcpListener::bind("127.0.0.1:0").expect("bind stalled server A");
        let addr_a = listener_a.local_addr().expect("addr A");
        let stop_a = Arc::new(AtomicBool::new(false));
        let stop_a_thread = stop_a.clone();
        let sockets_a = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let sockets_a_thread = sockets_a.clone();
        let server_a = std::thread::spawn(move || {
            for incoming in listener_a.incoming() {
                if stop_a_thread.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = incoming {
                    sockets_a_thread.lock().unwrap().push(stream);
                }
            }
        });

        let listener_b = TcpListener::bind("127.0.0.1:0").expect("bind fast server B");
        let addr_b = listener_b.local_addr().expect("addr B");
        let server_b = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener_b.accept() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone B"));
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let reply = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfast";
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let client = Arc::new(RnHttpClient::new());
        // Poll 24 stalled futures once so all 24 enter the C++ multi pool.
        let mut stalled_futures: Vec<_> = (0..24)
            .map(|i| {
                let request = http::Request::get(format!("http://{addr_a}/hang/{i}"))
                    .body(AsyncBody::empty())
                    .expect("build hung request");
                client.send(request)
            })
            .collect();
        futures::executor::block_on(async {
            use futures::future::FutureExt;
            for fut in &mut stalled_futures {
                assert!(fut.as_mut().now_or_never().is_none());
            }

            let start = std::time::Instant::now();
            let req_b = http::Request::get(format!("http://{addr_b}/fast"))
                .body(AsyncBody::empty())
                .expect("build fast request");
            let resp = client.send(req_b).await.expect("fast host B must succeed");
            assert_eq!(resp.status(), StatusCode::OK);
            let mut body = String::new();
            resp.into_body()
                .read_to_string(&mut body)
                .await
                .expect("read body B");
            assert_eq!(body, "fast");
            assert!(
                start.elapsed() < std::time::Duration::from_secs(2),
                "fast host B was starved behind stalled host A ({:?})",
                start.elapsed()
            );
        });

        // Dropping stalled futures cancels them via PendingRequestGuard.
        drop(stalled_futures);
        stop_a.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr_a);
        let _ = server_a.join();
        let _ = server_b.join();
        sockets_a.lock().unwrap().clear();
    }
}
