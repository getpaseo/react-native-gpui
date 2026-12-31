use crate::{node_view::RNNode, store::ViewStore};
use async_channel::{Receiver, Sender};
use base64::Engine;
use gpui::{point, px, AnyWindowHandle, App, AppContext, Entity};
use rn_gpui_sys::ffi::RectF;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::Write,
    net::TcpListener,
    sync::{
        mpsc::{self, SyncSender},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tungstenite::{accept, Message};

const PROTOCOL_VERSION: u32 = 1;

// SAFETY: the signatures match the definitions in the C++ host.
unsafe extern "C" {
    fn rn_gpui_http_requests_not_ignored(patterns: *const std::ffi::c_char) -> u64;
    fn rn_gpui_mount_batches_in_flight() -> u64;
    fn rn_gpui_pending_timers_due_within(window_ms: u64) -> u64;
    fn rn_gpui_pending_timers_dump(window_ms: u64, buffer: *mut u8, capacity: u64) -> u64;
    fn rn_gpui_websocket_messages_in_flight() -> u64;
    fn rn_gpui_pending_js_tasks() -> u64;
    fn rn_gpui_pending_js_tasks_dump(buffer: *mut u8, capacity: u64) -> u64;
    fn rn_gpui_native_animations_active() -> u64;
    fn rn_gpui_frame_demand() -> u64;
    fn rn_gpui_pending_work() -> u64;
    fn rn_gpui_rust_promises_in_flight(younger_than_ms: u64) -> u64;
    fn rn_gpui_request_reload();
    fn rn_gpui_reload_in_progress() -> bool;
    /// Counts the React instances created so far. It changes when a reload
    /// mounts a new one, which is how a caller waits for the replacement
    /// instead of guessing from an empty tree.
    fn rn_gpui_instance_generation() -> u64;
}

struct Request {
    value: Value,
    reply: SyncSender<Value>,
}

/// The generation of the React instance currently mounted, or 0 before the host
/// has created one. Reported by `hello`, `tree` and `reload` so a client can
/// wait for a *particular* instance after a reload.
#[cfg(target_os = "macos")]
fn dock_menu(command: &str, params: &Value) -> Value {
    use cocoa::base::id;
    use objc::{class, msg_send, sel, sel_impl};
    // SAFETY: AppKit is messaged on the main thread, where the driver runs; the
    // menu is the delegate's own and outlives this call.
    unsafe {
        let app: id = msg_send![class!(NSApplication), sharedApplication];
        let delegate: id = msg_send![app, delegate];
        let menu: id = msg_send![delegate, applicationDockMenu: app];
        if menu.is_null() {
            return json!({"titles": Vec::<String>::new()});
        }
        if command == "dockMenuPress" {
            let index = params.get("index").and_then(Value::as_i64).unwrap_or(0);
            let _: () = msg_send![menu, performActionForItemAtIndex: index as isize];
            return json!({"pressed": index});
        }
        let count: isize = msg_send![menu, numberOfItems];
        let titles: Vec<String> = (0..count)
            .map(|index| {
                let item: id = msg_send![menu, itemAtIndex: index];
                let title: id = msg_send![item, title];
                let bytes: *const std::os::raw::c_char = msg_send![title, UTF8String];
                std::ffi::CStr::from_ptr(bytes)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        json!({"titles": titles})
    }
}

#[cfg(not(target_os = "macos"))]
fn dock_menu(_command: &str, _params: &Value) -> Value {
    json!({"error": "the Dock menu is only available on macOS"})
}

fn write_clipboard_files(
    paths: Vec<std::path::PathBuf>,
    text: Option<String>,
    cx: &mut App,
) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let headless = std::env::var("RN_GPUI_TEST_HEADLESS").as_deref() == Ok("1");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let headless = true;

    if headless {
        let mut entries = vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
            paths.into(),
        ))];
        if let Some(text) = text {
            entries.push(gpui::ClipboardEntry::String(gpui::ClipboardString::new(
                text,
            )));
        }
        cx.write_to_clipboard(gpui::ClipboardItem { entries });
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        write_macos_pasteboard_files(&paths, text.as_deref())
    }
    #[cfg(target_os = "windows")]
    {
        write_windows_clipboard_files(&paths, text.as_deref())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        unreachable!()
    }
}

#[cfg(target_os = "macos")]
fn write_macos_pasteboard_files(
    paths: &[std::path::PathBuf],
    text: Option<&str>,
) -> Result<(), String> {
    use cocoa::base::{id, nil};
    use cocoa::foundation::{NSArray, NSAutoreleasePool, NSString};
    use objc::runtime::{BOOL, NO};
    use objc::{class, msg_send, sel, sel_impl};

    // SAFETY: NSPasteboard is messaged on the main thread from the test driver;
    // every allocated Foundation object is autoreleased within this local pool.
    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let pb: id = msg_send![class!(NSPasteboard), generalPasteboard];
        if pb == nil {
            let _: () = msg_send![pool, drain];
            return Err("generalPasteboard returned nil".to_string());
        }
        let filenames_type = NSString::alloc(nil).init_str("NSFilenamesPboardType");
        let _: id = msg_send![filenames_type, autorelease];
        let mut type_items = vec![filenames_type];
        let string_type = if text.is_some() {
            let ty = NSString::alloc(nil).init_str("public.utf8-plain-text");
            let _: id = msg_send![ty, autorelease];
            type_items.push(ty);
            Some(ty)
        } else {
            None
        };
        let types_array = NSArray::arrayWithObjects(nil, &type_items);
        let _: isize = msg_send![pb, declareTypes: types_array owner: nil];

        let mut ns_paths = Vec::with_capacity(paths.len());
        for path in paths {
            let s = NSString::alloc(nil).init_str(&path.to_string_lossy());
            let _: id = msg_send![s, autorelease];
            ns_paths.push(s);
        }
        let paths_array = NSArray::arrayWithObjects(nil, &ns_paths);
        let wrote_files: BOOL = msg_send![pb, setPropertyList: paths_array forType: filenames_type];
        let mut error = if wrote_files == NO {
            Some("NSPasteboard setPropertyList:forType: failed".to_string())
        } else {
            None
        };

        if error.is_none() {
            if let (Some(text), Some(string_type)) = (text, string_type) {
                let ns_text = NSString::alloc(nil).init_str(text);
                let _: id = msg_send![ns_text, autorelease];
                let wrote_text: BOOL = msg_send![pb, setString: ns_text forType: string_type];
                if wrote_text == NO {
                    error = Some("NSPasteboard setString:forType: failed".to_string());
                }
            }
        }

        let _: () = msg_send![pool, drain];
        if let Some(err) = error {
            Err(err)
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
fn write_windows_clipboard_files(
    paths: &[std::path::PathBuf],
    text: Option<&str>,
) -> Result<(), String> {
    use windows::core::Owned;
    use windows::Win32::Foundation::{HANDLE, POINT};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::DROPFILES;

    unsafe fn set_bytes(bytes: &[u8], format: u32) -> Result<(), String> {
        let global = Owned::new(
            GlobalAlloc(GMEM_MOVEABLE, bytes.len())
                .map_err(|error| format!("GlobalAlloc failed: {error}"))?,
        );
        let ptr = GlobalLock(*global);
        if ptr.is_null() {
            return Err("GlobalLock returned null".to_string());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(*global);
        SetClipboardData(format, Some(HANDLE(global.0)))
            .map_err(|error| format!("SetClipboardData failed: {error}"))?;
        // SetClipboardData transfers ownership of the HGLOBAL to the OS.
        std::mem::forget(global);
        Ok(())
    }

    let header = DROPFILES {
        pFiles: std::mem::size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: false.into(),
        fWide: true.into(),
    };
    let mut wide_paths: Vec<u16> = Vec::new();
    for path in paths {
        wide_paths.extend(path.to_string_lossy().encode_utf16());
        wide_paths.push(0);
    }
    wide_paths.push(0);
    let mut drop_bytes =
        Vec::with_capacity(std::mem::size_of::<DROPFILES>() + wide_paths.len() * 2);
    // SAFETY: DROPFILES is a plain repr(C) struct of integers.
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            (&header as *const DROPFILES).cast::<u8>(),
            std::mem::size_of::<DROPFILES>(),
        )
    };
    drop_bytes.extend_from_slice(header_bytes);
    for unit in wide_paths {
        drop_bytes.extend_from_slice(&unit.to_ne_bytes());
    }

    // SAFETY: Win32 clipboard functions are called on the main thread and paired
    // with CloseClipboard before returning.
    unsafe {
        OpenClipboard(None).map_err(|error| format!("OpenClipboard failed: {error}"))?;
        let result = (|| {
            EmptyClipboard().map_err(|error| format!("EmptyClipboard failed: {error}"))?;
            set_bytes(&drop_bytes, CF_HDROP.0 as u32)?;
            if let Some(text) = text {
                let mut text_bytes = Vec::with_capacity((text.len() + 1) * 2);
                for unit in text.encode_utf16().chain(std::iter::once(0u16)) {
                    text_bytes.extend_from_slice(&unit.to_ne_bytes());
                }
                set_bytes(&text_bytes, CF_UNICODETEXT.0 as u32)?;
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

fn instance_generation() -> u64 {
    // SAFETY: the C++ function takes no arguments and reads an atomic.
    unsafe { rn_gpui_instance_generation() }
}

pub(crate) fn start(app: &mut App, store: Entity<ViewStore>, window: AnyWindowHandle) {
    let token = std::env::var("RN_GPUI_TEST_DRIVER_TOKEN")
        .expect("RN_GPUI_TEST_DRIVER=1 requires RN_GPUI_TEST_DRIVER_TOKEN");
    if let Ok(path) = std::env::var("RN_GPUI_TEST_CA_FILE") {
        rn_gpui_sys::ffi::rn_gpui_network_set_ca_file(&path);
    }
    let listener =
        TcpListener::bind("127.0.0.1:0").expect("could not bind the GPUI test driver to loopback");
    let port = listener
        .local_addr()
        .expect("driver listener has address")
        .port();
    let (tx, rx) = async_channel::unbounded::<Request>();

    app.spawn(async move |cx| serve_commands(rx, store, window, cx).await)
        .detach();

    thread::Builder::new()
        .name("rn-gpui-test-driver".into())
        .spawn(move || serve_socket(listener, token, tx))
        .expect("could not start GPUI test driver thread");
    println!("RN_GPUI_TEST_DRIVER_PORT={port}");
    let _ = std::io::stdout().flush();
}

const LOG_BUFFER_CAPACITY: usize = 1000;

#[derive(Clone)]
struct LogEntry {
    seq: u64,
    timestamp_ms: u64,
    level: &'static str,
    target: String,
    message: String,
}

struct LogRing {
    capacity: usize,
    next_seq: u64,
    dropped: u64,
    entries: VecDeque<LogEntry>,
}

impl Default for LogRing {
    fn default() -> Self {
        Self::with_capacity(LOG_BUFFER_CAPACITY)
    }
}

impl LogRing {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next_seq: 1,
            dropped: 0,
            entries: VecDeque::new(),
        }
    }

    fn push(&mut self, timestamp_ms: u64, level: &'static str, target: &str, message: &str) {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(LogEntry {
            seq,
            timestamp_ms,
            level,
            target: target.to_owned(),
            message: message.to_owned(),
        });
    }

    fn query(
        &mut self,
        limit: Option<usize>,
        level: Option<&str>,
        after_seq: Option<u64>,
        clear: bool,
    ) -> Value {
        let max_rank = level.and_then(log_level_rank);
        let mut filtered: Vec<Value> = self
            .entries
            .iter()
            .filter(|entry| after_seq.is_none_or(|seq| entry.seq > seq))
            .filter(|entry| {
                max_rank.is_none_or(|limit_rank| {
                    log_level_rank(entry.level).is_some_and(|rank| rank <= limit_rank)
                })
            })
            .map(|entry| {
                json!({
                    "seq": entry.seq,
                    "timestampMs": entry.timestamp_ms,
                    "level": entry.level,
                    "target": entry.target,
                    "message": entry.message,
                })
            })
            .collect();
        let limit = limit.unwrap_or(200).min(LOG_BUFFER_CAPACITY);
        if filtered.len() > limit {
            let start = filtered.len() - limit;
            filtered.drain(0..start);
        }
        let dropped = self.dropped;
        let next_seq = self.next_seq;
        if clear {
            self.entries.clear();
        }
        json!({
            "entries": filtered,
            "nextSeq": next_seq,
            "dropped": dropped,
        })
    }
}

fn log_level_rank(level: &str) -> Option<u8> {
    match level.to_ascii_lowercase().as_str() {
        "error" => Some(1),
        "warn" => Some(2),
        "info" => Some(3),
        "debug" => Some(4),
        "trace" => Some(5),
        _ => None,
    }
}

fn log_ring() -> &'static Mutex<LogRing> {
    static RING: OnceLock<Mutex<LogRing>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(LogRing::default()))
}

pub(crate) fn record_log(record: &log::Record<'_>) {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64);
    let level = match record.level() {
        log::Level::Error => "error",
        log::Level::Warn => "warn",
        log::Level::Info => "info",
        log::Level::Debug => "debug",
        log::Level::Trace => "trace",
    };
    let message = format!("{}", record.args());
    let mut ring = log_ring().lock().unwrap_or_else(|e| e.into_inner());
    ring.push(timestamp_ms, level, record.target(), &message);
}

#[derive(Default)]
struct DriverInputState {
    held_button: Option<gpui::MouseButton>,
    held_modifiers: gpui::Modifiers,
}

fn modifiers_from_value(value: &Value) -> gpui::Modifiers {
    gpui::Modifiers {
        control: value
            .get("control")
            .or_else(|| value.get("ctrl"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        alt: value
            .get("alt")
            .or_else(|| value.get("option"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        shift: value.get("shift").and_then(Value::as_bool).unwrap_or(false),
        platform: value
            .get("platform")
            .or_else(|| value.get("meta"))
            .or_else(|| value.get("cmd"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        function: value
            .get("function")
            .or_else(|| value.get("fn"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn merge_modifiers(base: gpui::Modifiers, held: gpui::Modifiers) -> gpui::Modifiers {
    gpui::Modifiers {
        control: base.control || held.control,
        alt: base.alt || held.alt,
        shift: base.shift || held.shift,
        platform: base.platform || held.platform,
        function: base.function || held.function,
    }
}

fn modifiers_json(modifiers: gpui::Modifiers) -> Value {
    json!({
        "control": modifiers.control,
        "alt": modifiers.alt,
        "shift": modifiers.shift,
        "platform": modifiers.platform,
        "function": modifiers.function,
    })
}

fn set_modifier_token(token: &str, held: &mut gpui::Modifiers, pressed: bool) -> bool {
    match token.trim().to_ascii_lowercase().as_str() {
        "control" | "ctrl" => {
            held.control = pressed;
            true
        }
        "alt" | "option" | "opt" => {
            held.alt = pressed;
            true
        }
        "shift" => {
            held.shift = pressed;
            true
        }
        "meta" | "cmd" | "command" | "super" | "win" | "platform" => {
            held.platform = pressed;
            true
        }
        "mod" | "cmdorctrl" | "commandorcontrol" | "cmdorcontrol" | "secondary" => {
            if cfg!(target_os = "macos") {
                held.platform = pressed;
            } else {
                held.control = pressed;
            }
            true
        }
        "fn" | "function" => {
            held.function = pressed;
            true
        }
        _ => false,
    }
}

fn parse_driver_keystroke(raw: &str) -> Result<gpui::Keystroke, String> {
    let key = if raw.contains('+') && raw.trim() != "+" {
        crate::desktop::keymap::parse_shortcut(raw)?
    } else {
        let key = raw.replace(
            "mod-",
            if cfg!(target_os = "macos") {
                "cmd-"
            } else {
                "ctrl-"
            },
        );
        match key.rsplit_once('-') {
            Some((modifiers, name)) if !name.is_empty() => {
                format!(
                    "{modifiers}-{}",
                    crate::desktop::keymap::gpui_key_name(name)
                )
            }
            _ => crate::desktop::keymap::gpui_key_name(&key),
        }
    };
    gpui::Keystroke::parse_with_os(&key, crate::desktop::keymap::host_os())
        .map_err(|error| format!("invalid keystroke {key:?}: {error}"))
}

fn apply_modifiers(
    window: &mut gpui::Window,
    app: &mut App,
    held: &mut gpui::Modifiers,
    next: gpui::Modifiers,
    capslock: bool,
) -> Value {
    *held = next;
    draw_frame(window, app);
    window.dispatch_event(
        gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent {
            modifiers: *held,
            capslock: gpui::Capslock { on: capslock },
        }),
        app,
    );
    json!({"dispatched": true, "modifiers": modifiers_json(*held)})
}

fn is_folded_driver_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!((chars.next(), chars.next()), (Some(character), None) if !character.is_ascii_alphabetic())
}

fn restore_modifiers_if_changed(
    window: &mut gpui::Window,
    app: &mut App,
    dispatched: gpui::Modifiers,
    held: gpui::Modifiers,
) {
    if dispatched != held {
        window.dispatch_event(
            gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent {
                modifiers: held,
                capslock: Default::default(),
            }),
            app,
        );
    }
}

fn dispatch_with_folded_shift(
    window: &mut gpui::Window,
    app: &mut App,
    held: gpui::Modifiers,
    mut keystroke: gpui::Keystroke,
    dispatch: impl FnOnce(&mut gpui::Window, &mut App, gpui::Keystroke),
) {
    let effective = merge_modifiers(keystroke.modifiers, held);
    // Real OS backends report Shift via ModifiersChanged (window.modifiers())
    // and clear keystroke.modifiers.shift for single non-letter characters.
    let folded_shift = effective.shift && is_folded_driver_key(&keystroke.key);
    keystroke.modifiers = if folded_shift {
        gpui::Modifiers {
            shift: false,
            ..effective
        }
    } else {
        effective
    };
    if folded_shift {
        if effective != held {
            window.dispatch_event(
                gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent {
                    modifiers: effective,
                    capslock: Default::default(),
                }),
                app,
            );
        }
        dispatch(window, app, keystroke);
        restore_modifiers_if_changed(window, app, effective, held);
    } else {
        dispatch(window, app, keystroke);
    }
}

fn dispatch_pointer_with_modifiers(
    window: &mut gpui::Window,
    app: &mut App,
    modifiers: gpui::Modifiers,
    held: gpui::Modifiers,
    dispatch: impl FnOnce(&mut gpui::Window, &mut App),
) {
    dispatch(window, app);
    restore_modifiers_if_changed(window, app, modifiers, held);
}

fn apply_key_down(
    window: &mut gpui::Window,
    app: &mut App,
    held: &mut gpui::Modifiers,
    key: &str,
    is_held: bool,
    prefer_character_input: bool,
) -> Result<Value, String> {
    if set_modifier_token(key, held, true) {
        draw_frame(window, app);
        window.dispatch_event(
            gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent {
                modifiers: *held,
                capslock: Default::default(),
            }),
            app,
        );
        return Ok(json!({
            "dispatched": true,
            "modifier": true,
            "modifiers": modifiers_json(*held),
        }));
    }
    let keystroke = parse_driver_keystroke(key)?;
    draw_frame(window, app);
    dispatch_with_folded_shift(window, app, *held, keystroke, |window, app, keystroke| {
        if is_held || prefer_character_input {
            window.dispatch_event(
                gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                    keystroke,
                    is_held,
                    prefer_character_input,
                }),
                app,
            );
        } else {
            window.dispatch_keystroke(keystroke, app);
        }
    });
    Ok(json!({"dispatched": true, "modifier": false}))
}

fn apply_key_up(
    window: &mut gpui::Window,
    app: &mut App,
    held: &mut gpui::Modifiers,
    key: &str,
) -> Result<Value, String> {
    if set_modifier_token(key, held, false) {
        draw_frame(window, app);
        window.dispatch_event(
            gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent {
                modifiers: *held,
                capslock: Default::default(),
            }),
            app,
        );
        return Ok(json!({
            "dispatched": true,
            "modifier": true,
            "modifiers": modifiers_json(*held),
        }));
    }
    let keystroke = parse_driver_keystroke(key)?;
    draw_frame(window, app);
    dispatch_with_folded_shift(window, app, *held, keystroke, |window, app, keystroke| {
        window.dispatch_event(
            gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
            app,
        );
    });
    Ok(json!({"dispatched": true, "modifier": false}))
}

fn apply_press(
    window: &mut gpui::Window,
    app: &mut App,
    held: &gpui::Modifiers,
    key: &str,
) -> Result<(), String> {
    let keystroke = parse_driver_keystroke(key)?;
    draw_frame(window, app);
    dispatch_with_folded_shift(window, app, *held, keystroke, |window, app, keystroke| {
        window.dispatch_keystroke(keystroke.clone(), app);
        window.dispatch_event(
            gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
            app,
        );
    });
    Ok(())
}

fn focus_readout_for_store(store: &Entity<ViewStore>, window: &gpui::Window, cx: &App) -> Value {
    let focused = store
        .read(cx)
        .tree
        .borrow()
        .nodes
        .iter()
        .find_map(|(tag, node)| {
            node.focus_handle
                .as_ref()
                .is_some_and(|handle| handle.is_focused(window))
                .then(|| {
                    json!({
                        "tag": *tag,
                        "testID": node.view.test_id,
                        "component": node.component,
                        "role": node.view.accessibility_role,
                        "label": node.view.accessibility_label,
                    })
                })
        });
    json!({
        "focusedTag": focused.as_ref().and_then(|node| node.get("tag")).cloned().unwrap_or(Value::Null),
        "focusedNode": focused.unwrap_or(Value::Null),
    })
}

async fn serve_commands(
    rx: Receiver<Request>,
    store: Entity<ViewStore>,
    window: AnyWindowHandle,
    cx: &mut gpui::AsyncApp,
) {
    let mut input_state = DriverInputState::default();
    while let Ok(request) = rx.recv().await {
        let id = request.value.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("");
        let params = request.value.get("params").cloned().unwrap_or(json!({}));

        let result = match method {
            "hello" => {
                let (width, height, scale) = cx
                    .update_window(window, |_, window, _| {
                        let size = window.viewport_size();
                        (
                            f32::from(size.width),
                            f32::from(size.height),
                            window.scale_factor(),
                        )
                    })
                    .unwrap_or((0.0, 0.0, 1.0));
                json!({"protocol": PROTOCOL_VERSION, "platform": "desktop", "scale": scale,
                    // The React instance this tree belongs to. A client uses it
                    // to wait for the replacement after a reload; it is 0 only
                    // before the host has created any instance at all.
                    "generation": instance_generation(),
                    // Every backend that implements `Window::render_to_image` can
                    // answer `screenshot`: gpui_macos/metal, gpui_linux (X11 and
                    // Wayland) and gpui_windows/Direct3D all do.
                    "capture": cfg!(feature = "visual-capture") && cfg!(any(target_os = "macos", target_os = "linux", target_os = "windows")),
                    "animationsDisabled": crate::animation_policy::animations_disabled(),
                    "windowSize": {"width": width, "height": height}, "appName": std::env::var("RN_GPUI_APP_ID").unwrap_or_default()})
            }
            "getWindowBounds" => cx.update_window(window, |_,window,_| {
                let bounds = window.bounds();
                    #[cfg(target_os = "macos")]
                    let hidden = !crate::native_view::test_window_visible(window);
                    // Offscreen test windows are created unmapped on Linux, so
                    // the X11 map state reports them as hidden; a real window
                    // session stays viewable.
                    #[cfg(target_os = "linux")]
                    let hidden = crate::desktop::platform_window::is_minimized(window);
                    // A window created with `show: false` (the offscreen test
                    // mode) is not `IsWindowVisible`; a real one is, even when
                    // another window covers it.
                    #[cfg(target_os = "windows")]
                    let hidden = crate::desktop::platform_window::is_hidden(window);
                    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
                    let hidden = false;
                json!({"x":f32::from(bounds.origin.x),"y":f32::from(bounds.origin.y),"width":f32::from(bounds.size.width),"height":f32::from(bounds.size.height), "hidden":hidden})
            }).unwrap_or_else(|error|json!({"error":error.to_string()})),
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            "compositeCapture" => cx
                .update_window(window, |_, window, _| {
                    match composite_png(window) {
                        Ok((png, width, height)) => json!({
                            "png": base64::engine::general_purpose::STANDARD.encode(png),
                            "width": width,
                            "height": height,
                            "scale": window.scale_factor(),
                            "viewport": {
                                "width": f32::from(window.viewport_size().width),
                                "height": f32::from(window.viewport_size().height),
                            },
                        }),
                        Err(error) => json!({"error": error}),
                    }
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()})),
            "compositionLayers" => cx
                .update_window(window, |_, window, _| {
                    json!({"count": window.composed_scene_layers().len()})
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()})),
            "nativeSurfaces" => {
                let (scale, layers) = cx
                    .update_window(window, |_, window, _| {
                        (window.scale_factor(), window.composed_scene_layers())
                    })
                    .unwrap_or((1.0, Vec::new()));
                let ops = |surface| {
                    layers
                        .iter()
                        .find(|layer| layer.surface == surface)
                        .map_or(0, |layer| layer.ranges.iter().map(|range| range.len()).sum())
                };
                let base_ops: usize = layers.first().map_or(0, |layer| {
                    layer.ranges.iter().map(|range| range.len()).sum()
                });
                cx.update_entity(&store, |store, _| {
                    let tree = store.tree.borrow();
                    let mut surfaces: Vec<Value> = tree
                        .nodes
                        .iter()
                        .filter_map(|(tag, node)| {
                            let surface = node.native_surface()?;
                            let mut state = surface.test_state(scale);
                            state["tag"] = json!(tag);
                            state["testID"] = json!(node.view.test_id);
                            state["aboveOps"] = json!(ops(surface.above()));
                            state["baseOps"] = json!(base_ops);
                            Some(state)
                        })
                        .collect();
                    surfaces.sort_by_key(|surface| surface["tag"].as_i64());
                    json!({"surfaces": surfaces})
                })
            }
            "hostCounters" => {
                use crate::counters::{read, reset, Counter};
                let counters = json!({
                    "hostRegistryLookups": read(Counter::HostRegistryLookups),
                    "hostEntryLookups": rn_gpui_sys::ffi::hostEntryLookups(),
                    "nativeSurfaceWalkNodes": read(Counter::NativeSurfaceWalkNodes),
                    "hostPropsBytesCopied": read(Counter::HostPropsBytesCopied),
                    "hostUpdateCalls": read(Counter::HostUpdateCalls),
                    "hostReportsDelivered": read(Counter::HostReportsDelivered),
                    "nativeOpsApplied": read(Counter::NativeOpsApplied),
                    "nativeApplyMicros": read(Counter::NativeApplyMicros),
                    "nativeRenderMicros": read(Counter::NativeRenderMicros),
                    "nativeInstancesCreated": read(Counter::NativeInstancesCreated),
                    "nativeInstancesRecycled": read(Counter::NativeInstancesRecycled),
                    "nativeRootHolds": read(Counter::NativeRootHolds),
                    "nativeRootHeldMs": read(Counter::NativeRootHeldMicros) as f64 / 1000.0,
                    "nativeRootHoldsSkipped": read(Counter::NativeRootHoldsSkipped),
                    "animatedPropsApplied": read(Counter::AnimatedPropsApplied),
                    "inheritedNodesWalked": read(Counter::InheritedNodesWalked),
                    "snapshotsCopied": read(Counter::SnapshotsCopied),
                });
                if params.get("reset").and_then(Value::as_bool).unwrap_or(false) {
                    reset();
                    rn_gpui_sys::ffi::resetHostEntryLookups();
                }
                counters
            }
            "displays" => cx.update(|cx| {
                let primary = cx.primary_display().map(|display| display.id());
                let rect = |bounds: gpui::Bounds<gpui::Pixels>| {
                    json!({
                        "x": f32::from(bounds.origin.x),
                        "y": f32::from(bounds.origin.y),
                        "width": f32::from(bounds.size.width),
                        "height": f32::from(bounds.size.height),
                    })
                };
                json!(cx
                    .displays()
                    .iter()
                    .map(|display| json!({
                        "primary": Some(display.id()) == primary,
                        "bounds": rect(display.bounds()),
                        "visibleBounds": rect(display.visible_bounds()),
                        "scaleFactor": crate::desktop::background::display_scale(
                            display.id().into()
                        ),
                    }))
                    .collect::<Vec<_>>())
            }),
            "getWindowSize" => cx
                .update_window(window, |_, window, _| {
                    let size = window.viewport_size();
                    json!({"width": f32::from(size.width), "height":f32::from(size.height)})
                })
                .unwrap_or_else(|error| json!({"error":error.to_string()})),
            "dockMenu" | "dockMenuPress" => dock_menu(method, &params),
            "layoutStats" => {
                let reset = params.get("reset").and_then(Value::as_bool).unwrap_or(false);
                cx.update_window(window, |_, window, cx| {
                    let (views, boundary_entity_count, max_boundary_depth) =
                        crate::store::store_from(cx).map_or((0, 0, 0), |store| {
                            let tree = store.read(cx).tree.borrow();
                            let (boundaries, max_depth) = tree.boundary_stats();
                            (tree.nodes.len(), boundaries, max_depth)
                        });
                    let stats = window.layout_stats();
                    let target_at = crate::wheel::target_at_stats(reset);
                    let scroll_deltas = crate::wheel::scroll_delta_stats(reset);
                    let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1000.0;
                    let report = json!({
                        "frames": stats.frames,
                        "nodesCreated": stats.nodes_created,
                        "nodesReused": stats.nodes_reused,
                        "nodesFreed": stats.nodes_freed,
                        "styleCompares": stats.style_compares,
                        "styleWrites": stats.style_writes,
                        "childrenWrites": stats.children_writes,
                        "measureRebinds": stats.measure_rebinds,
                        "measurementsKept": stats.measurements_kept,
                        "measurementsReplayed": stats.measurements_replayed,
                        "measureCalls": stats.measure_calls,
                        "measureMs": ms(stats.measure_time),
                        "computeLayoutCalls": stats.compute_layout_calls,
                        "buildMs": ms(stats.build_time),
                        "prepaintMs": ms(stats.prepaint_time),
                        "paintMs": ms(stats.paint_time),
                        "computeLayoutMs": ms(stats.compute_layout_time),
                        "linesShaped": stats.lines_shaped,
                        "shapeMs": ms(stats.shape_time),
                        "viewsBuilt": stats.views_built,
                        "viewsReused": stats.views_reused,
                        "layerFramesComposited": stats.layer_frames_composited,
                        "layerFramesRepainted": stats.layer_frames_repainted,
                        "tilesDirtied": stats.tiles_dirtied,
                        "layerRebuildsForInput": stats.layer_rebuilds_for_input,
                        "layersDemoted": stats.layers_demoted,
                        "layoutNodes": window.layout_node_count(),
                        "views": views,
                        "boundaryEntityCount": boundary_entity_count,
                        "maxBoundaryDepth": max_boundary_depth,
                        "targetAtCalls": target_at.0,
                        "targetAtMs": target_at.1,
                        "scrollEvents": scroll_deltas.0,
                        "scrollEventsWholePixel": scroll_deltas.1,
                    });
                    if reset {
                        window.reset_layout_stats();
                    }
                    report
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()}))
            }
            "windowAlpha" => cx
                .update_window(window, |_, window, _| {
                    json!({
                        "alpha": crate::desktop::platform_window::window_alpha(window),
                        "revealedBy": crate::desktop::windows::last_reveal(),
                    })
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()})),
            "tooltip" => {
                let active = crate::tooltip::active();
                #[cfg(target_os = "macos")]
                let (owner_text, tracking_areas) = cx
                    .update_window(window, |_, window, _| {
                        crate::tooltip::native_probe(window, active.as_ref().map_or(0, |a| a.tag))
                    })
                    .unwrap_or((None, 0));
                #[cfg(not(target_os = "macos"))]
                let (owner_text, tracking_areas): (Option<String>, usize) = (None, 0);
                let drawn = crate::tooltip::drawn();
                json!({
                    "mode": crate::tooltip::mode(),
                    "tag": active.as_ref().map(|active| active.tag),
                    "text": active.as_ref().map(|active| active.text.clone()),
                    "rect": active.as_ref().map(|active| active.rect),
                    "drawn": drawn.map(|drawn| drawn.text),
                    "ownerText": owner_text,
                    "trackingAreas": tracking_areas,
                })
            }
            "focusWindow" => {
                let offscreen = std::env::var("RN_GPUI_TEST_OFFSCREEN").as_deref() == Ok("1");
                if !offscreen && crate::desktop::background::enabled() {
                    // A background run is never the operating system's active
                    // application, so the window is made active logically.
                    cx.update(|cx| {
                        crate::desktop::windows::simulate_activation(cx, 1, true)
                            .map(|_| json!({"focused": true}))
                            .unwrap_or_else(|error| error.to_json_value())
                    })
                } else {
                let hwnd = cx.update_window(window, |_, window, _| {
                    if offscreen {
                        return None;
                    }
                    window.activate_window();
                    #[cfg(target_os = "windows")]
                    return window_hwnd(window);
                    #[cfg(not(target_os = "windows"))]
                    None::<isize>
                });
                // The calls send activation messages that re-enter the window
                // procedure, so they run after the window update has returned.
                #[cfg(target_os = "windows")]
                if let Ok(Some(hwnd)) = hwnd {
                    bring_to_front(hwnd);
                }
                match hwnd {
                    Ok(_) => json!({"focused":true}),
                    Err(error) => json!({"error":error.to_string()}),
                }
                }
            }
            "setScrollerStyle" => {
                let legacy = params.get("legacy").and_then(Value::as_bool).unwrap_or(false);
                cx.update(|cx| crate::scroller_style::set_for_test(legacy, cx));
                json!({"legacy": legacy})
            }
            "setWindowActive" => {
                let key = params.get("windowId").and_then(Value::as_u64).unwrap_or(1) as u32;
                let active = params.get("active").and_then(Value::as_bool).unwrap_or(true);
                cx.update(|cx| {
                    crate::desktop::windows::simulate_activation(cx, key, active)
                        .unwrap_or_else(|error| error.to_json_value())
                })
            }
            "focusReadout" => {
                let mirror = crate::desktop::window_mirror::get(1)
                    .and_then(|state| state.get("isFocused").cloned())
                    .unwrap_or(Value::Null);
                #[cfg(target_os = "windows")]
                let mut readout = cx
                    .update_window(window, |_, window, _| window_hwnd(window))
                    .ok()
                    .flatten()
                    .map(focus_readout)
                    .unwrap_or_else(|| json!({}));
                #[cfg(not(target_os = "windows"))]
                let mut readout = json!({});
                if let Ok(focus) =
                    cx.update_window(window, |_, window, cx| focus_readout_for_store(&store, window, cx))
                {
                    if let Some(object) = readout.as_object_mut() {
                        object.insert("focusedTag".to_owned(), focus["focusedTag"].clone());
                        object.insert("focusedNode".to_owned(), focus["focusedNode"].clone());
                    }
                }
                readout["mirrorIsFocused"] = mirror;
                readout
            }
            "logs" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let level = params.get("level").and_then(Value::as_str);
                let after_seq = params.get("afterSeq").and_then(Value::as_u64);
                let clear = params
                    .get("clear")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut ring = log_ring().lock().unwrap_or_else(|e| e.into_inner());
                ring.query(limit, level, after_seq, clear)
            }
            "a11yTree" => {
                let activated = cx
                    .update_window(window, |_, window, _| {
                        static ASKED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if window.is_a11y_active()
                            || ASKED.swap(true, std::sync::atomic::Ordering::Relaxed)
                        {
                            return false;
                        }
                        #[cfg(target_os = "macos")]
                        crate::native_view::activate_accessibility_probe(window);
                        #[cfg(target_os = "windows")]
                        activate_accessibility_probe(window);
                        window.refresh();
                        true
                    })
                    .unwrap_or(false);
                if activated {
                    wait_for_frame(window, cx, Duration::from_millis(16)).await;
                    wait_for_frame(window, cx, Duration::from_millis(16)).await;
                }
                cx.update_window(window, |_, window, _| window.debug_a11y_tree_json())
                    .map(|tree| {
                        tree.and_then(|tree| serde_json::from_str::<Value>(&tree).ok())
                            .unwrap_or(Value::Null)
                    })
                    .unwrap_or_else(|error| json!({"error":error.to_string()}))
            }
            "a11yNode" => {
                #[cfg(target_os = "macos")]
                {
                    let identifier = params
                        .get("identifier")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    cx.update_window(window, |_, window, _| {
                        crate::native_view::test_accessibility_node(window, identifier)
                    })
                    .ok()
                    .flatten()
                    .unwrap_or(Value::Null)
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                {
                    // Resolve through GPUI's own AccessKit tree: the node whose
                    // author id (Element::accessibility_id, set from the React
                    // Native testID) matches. On Linux AccessKit's AT-SPI adapter
                    // publishes the same tree; on Windows it maps the author id
                    // to the UI Automation `AutomationId`, so no external client
                    // is needed to read it back here.
                    #[cfg(target_os = "windows")]
                    let _ = cx.update_window(window, |_, window, _| {
                        activate_accessibility_probe(window);
                        window.refresh();
                    });
                    let identifier = params
                        .get("identifier")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tree = cx
                        .update_window(window, |_, window, _| window.debug_a11y_tree_json())
                        .ok()
                        .flatten()
                        .and_then(|tree| serde_json::from_str::<Value>(&tree).ok());
                    match tree {
                        None => {
                            json!({"error":"the native accessibility tree is unavailable"})
                        }
                        Some(tree) => {
                            let node = tree
                                .get("nodes")
                                .and_then(Value::as_object)
                                .and_then(|nodes| {
                                    nodes.values().find(|node| {
                                        node.get("author_id").and_then(Value::as_str)
                                            == Some(identifier)
                                            && node
                                                .get("aria")
                                                .and_then(|aria| aria.get("hidden"))
                                                .and_then(Value::as_bool)
                                                != Some(true)
                                    })
                                })
                                .cloned();
                            match node {
                                Some(node) => {
                                    let aria =
                                        node.get("aria").cloned().unwrap_or(Value::Null);
                                    let text = |key: &str| {
                                        aria.get(key).and_then(Value::as_str).unwrap_or("")
                                    };
                                    let label = text("label");
                                    let value = text("value");
                                    json!({
                                        "identifier": identifier,
                                        "name": if label.is_empty() { value } else { label },
                                        "role": text("role"),
                                        "hint": text("description"),
                                        "enabled": aria.get("disabled").and_then(Value::as_bool) != Some(true),
                                    })
                                }
                                None => Value::Null,
                            }
                        }
                    }
                }
                #[cfg(not(any(
                    target_os = "macos",
                    target_os = "linux",
                    target_os = "windows"
                )))]
                {
                    json!({"error":"Native identifier lookup is pending platform testing; use a11yTree"})
                }
            }
            "reload" => {
                // The generation *before* the request: the reload happens on
                // another thread, so the reply carries the value the caller has
                // to wait past, not the one it will end up at.
                let generation = instance_generation();
                // SAFETY: the C++ function takes no arguments and queues a reload.
                unsafe {
                    rn_gpui_request_reload();
                }
                json!({"reloading":true, "generation": generation})
            }
            "setAnimationsEnabled" => match params.get("enabled").and_then(Value::as_bool) {
                Some(enabled) => {
                    crate::animation_policy::set_animations_disabled(!enabled);
                    json!({"enabled": enabled})
                }
                None => {
                    json!({"error": "setAnimationsEnabled requires a boolean enabled value"})
                }
            },
            "setWindowSize" => {
                let width = params.get("width").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let height = params.get("height").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
                    json!({"error": "setWindowSize requires positive finite width and height"})
                } else {
                    let requested = gpui::size(px(width), px(height));
                    let resized = cx.update_window(window, move |_root, window, app| {
                        window.resize(requested);
                        window.bounds_changed(app);
                    });
                    match resized {
                        Err(error) => json!({"error": error.to_string()}),
                        Ok(()) => {
                            // A window manager applies the resize asynchronously,
                            // so wait (bounded) until the new size takes effect. A
                            // never-mapped window has it immediately.
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(2);
                            let reply = loop {
                                let size = cx
                                    .update_window(window, |_, window, app| {
                                        window.bounds_changed(app);
                                        window.viewport_size()
                                    })
                                    .unwrap_or_default();
                                if (f32::from(size.width), f32::from(size.height))
                                    == (width, height)
                                    || std::time::Instant::now() >= deadline
                                {
                                    break json!({
                                        "width": f32::from(size.width),
                                        "height": f32::from(size.height),
                                    });
                                }
                                wait_for_frame(window, cx, std::time::Duration::from_millis(16))
                                    .await;
                            };
                            // React lays the surface out at the new size later: a
                            // resize soon after another is held back for the
                            // store's resize interval, and the layout is a JS
                            // commit. Frames, hit tests and screenshots taken
                            // before it lands see the old layout, so wait
                            // (bounded) until the surface's top views fill it.
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            let mut laid_out = false;
                            while std::time::Instant::now() < deadline {
                                laid_out = cx.update_entity(&store, |store, cx| {
                                    store.window_layout_matches_size(window, cx)
                                });
                                if laid_out {
                                    break;
                                }
                                wait_for_frame(window, cx, std::time::Duration::from_millis(16))
                                    .await;
                            }
                            let mut reply = reply;
                            reply["laidOut"] = json!(laid_out);
                            reply
                        }
                    }
                }
            }
            "query" | "tree" | "getProps" => {
                let viewport = cx
                    .update_window(window, |_, window, _| {
                        let size = window.viewport_size();
                        RectF {
                            x: 0.0,
                            y: 0.0,
                            w: f32::from(size.width) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                            h: f32::from(size.height) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                        }
                    })
                    .unwrap_or_default();
                cx.update_entity(&store, |store, cx| match method {
                    "query" => query(store, &params, viewport, cx),
                    "tree" => tree(store, cx),
                    _ => get_props(store, &params, cx),
                })
            }
            "click" => {
                // A screen transition paints its card away from the frame
                // `node_visible_frame` reports, so a click dispatched now would
                // land next to the node it names (`waitForIdle` waits for it, but
                // a click that follows a push does not always reach that wait).
                // `wait_for_frame` keeps drawing, which is what advances the
                // transition.
                let settle_until = Instant::now() + Duration::from_millis(1_000);
                while Instant::now() < settle_until
                    && cx.update_entity(&store, |store, cx| {
                        store
                            .tree
                            .borrow()
                            .nodes
                            .values()
                            .any(|node| node.transition_active(cx))
                    })
                {
                    if !wait_for_frame(window, cx, Duration::from_millis(16)).await {
                        break;
                    }
                }
                let viewport = cx
                    .update_window(window, |_, window, _| {
                        let size = window.viewport_size();
                        RectF {
                            x: 0.0,
                            y: 0.0,
                            w: f32::from(size.width) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                            h: f32::from(size.height) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                        }
                    })
                    .ok();
                let target = viewport.and_then(|viewport| {
                    cx.update_entity(&store, |store, cx| {
                        let tag = params.get("tag").and_then(Value::as_i64)? as i32;
                        if let Some((position, root_tag)) =
                            crate::builtins::native_root::pointer_target(tag)
                        {
                            return Some(Ok((position, root_tag)));
                        }
                        let disabled = store.tree.borrow().nodes.get(&tag)?.view.accessibility_disabled;
                        if disabled {
                            return Some(Err("click target is disabled"));
                        }
                        let frame = node_visible_frame(store, tag, viewport, cx);
                        Some(frame.map_or(Err("click target is not visible"), |frame| {
                            Ok((
                                frame_center(frame, window_offset(store, tag, cx)),
                                tag,
                            ))
                        }))
                    })
                });
                match target {
                    Some(Ok((position, tag))) => {
                        let button = match params.get("button").and_then(Value::as_str) {
                            Some("right") => gpui::MouseButton::Right,
                            Some("middle") => gpui::MouseButton::Middle,
                            Some("back") => gpui::MouseButton::Navigate(gpui::NavigationDirection::Back),
                            Some("forward") => gpui::MouseButton::Navigate(gpui::NavigationDirection::Forward),
                            _ => gpui::MouseButton::Left,
                        };
                        let click_count = params
                            .get("clickCount")
                            .and_then(Value::as_u64)
                            .unwrap_or(1)
                            .clamp(1, 3) as usize;
                        let held = input_state.held_modifiers;
                        let modifiers = merge_modifiers(
                            modifiers_from_value(&params.get("modifiers").cloned().unwrap_or(Value::Null)),
                            held,
                        );
                        let moved = cx.update_window(window, move |_root, window, app| {
                            draw_frame(window, app);
                            window.dispatch_event(
                                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                    position,
                                    pressed_button: None,
                                    modifiers: held,
                                    ..Default::default()
                                }),
                                app,
                            );
                        });
                        if let Err(error) = moved {
                            json!({"error": error.to_string()})
                        } else {
                            let hit = cx.read_entity(&store, |store, _| {
                                let hit_chain = store.hovered.borrow().clone();
                                (hit_chain.contains(&tag), hit_chain.first().copied())
                            });
                            if !hit.0 {
                                let cover = hit
                                    .1
                                    .and_then(|cover_tag| {
                                        cx.update_entity(&store, |store, _| {
                                            store.tree.borrow().nodes.get(&cover_tag).map(|node| {
                                                format!("{} tag={cover_tag}", node.component)
                                            })
                                        })
                                    })
                                    .unwrap_or_else(|| "no hit target".to_owned());
                                json!({"error": format!("click target tag {tag} is covered by {cover}")})
                            } else {
                                let dispatched =
                                    cx.update_window(window, move |_root, window, app| {
                                        draw_frame(window, app);
                                        trace_input_dispatch("input");
                                        dispatch_pointer_with_modifiers(
                                            window,
                                            app,
                                            modifiers,
                                            held,
                                            |window, app| {
                                                window.dispatch_event(
                                                    gpui::PlatformInput::MouseDown(
                                                        gpui::MouseDownEvent {
                                                            button,
                                                            position,
                                                            click_count,
                                                            modifiers,
                                                            ..Default::default()
                                                        },
                                                    ),
                                                    app,
                                                );
                                                window.dispatch_event(
                                                    gpui::PlatformInput::MouseUp(
                                                        gpui::MouseUpEvent {
                                                            button,
                                                            position,
                                                            click_count,
                                                            modifiers,
                                                            ..Default::default()
                                                        },
                                                    ),
                                                    app,
                                                );
                                            },
                                        );
                                    });
                                match dispatched {
                                    Ok(()) => json!({"clicked": true}),
                                    Err(error) => json!({"error": error.to_string()}),
                                }
                            }
                        }
                    }
                    Some(Err(error)) => json!({"error": error}),
                    None => json!({"error": "click requires a mounted tag"}),
                }
            }
            "hover" | "scroll" | "pinch" => {
                let viewport = cx
                    .update_window(window, |_, window, _| {
                        let size = window.viewport_size();
                        RectF {
                            x: 0.0,
                            y: 0.0,
                            w: f32::from(size.width) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                            h: f32::from(size.height) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                        }
                    })
                    .ok();
                let target = viewport.and_then(|viewport| {
                    cx.read_entity(&store, |store, cx| {
                        let tag = params.get("tag").and_then(Value::as_i64)? as i32;
                        if let Some((position, root_tag)) =
                            crate::builtins::native_root::pointer_target(tag)
                        {
                            return Some(Ok((root_tag, position)));
                        }
                        let disabled = store.tree.borrow().nodes.get(&tag)?.view.accessibility_disabled;
                        if disabled {
                            return Some(Err("pointer target is disabled"));
                        }
                        Some(node_visible_frame(store, tag, viewport, cx).map_or(
                            Err("pointer target is not visible"),
                            |frame| {
                                Ok((
                                    tag,
                                    frame_center(frame, window_offset(store, tag, cx)),
                                ))
                            },
                        ))
                    })
                });
                match target {
                    Some(Ok((tag, position))) => {
                        let kind = method.to_owned();
                        let dx = params.get("dx").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let dy = params.get("dy").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let phased = params.get("phase").is_some();
                        let touch_phase = match params.get("phase").and_then(Value::as_str) {
                            Some("started") => gpui::TouchPhase::Started,
                            Some("ended") => gpui::TouchPhase::Ended,
                            _ => gpui::TouchPhase::Moved,
                        };
                        let lines = params.get("lines").and_then(Value::as_bool).unwrap_or(false);
                        let held_modifiers = input_state.held_modifiers;
                        let modifiers = merge_modifiers(
                            modifiers_from_value(&params.get("modifiers").cloned().unwrap_or(Value::Null)),
                            held_modifiers,
                        );
                        let pinch_delta = params.get("delta").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let scroll_delta = if lines {
                            gpui::ScrollDelta::Lines(point(dx, dy))
                        } else {
                            gpui::ScrollDelta::Pixels(point(px(dx), px(dy)))
                        };
                        let preflight = cx.update_window(window, move |_root, window, app| {
                            draw_frame(window, app);
                            window.dispatch_event(
                                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                    position,
                                    pressed_button: None,
                                    modifiers: held_modifiers,
                                    ..Default::default()
                                }),
                                app,
                            );
                        });
                        let hit = if preflight.is_ok() {
                            Some(cx.read_entity(&store, |store, _| {
                                let chain = store.hovered.borrow().clone();
                                (chain.contains(&tag), chain.first().copied())
                            }))
                        } else {
                            None
                        };
                        let mut draw_ms = 0.0f64;
                        let mut rendered = 0usize;
                        let mut rendered_total = 0usize;
                        let mut a11y_active = false;
                        let interval_ms = params
                            .get("intervalMs")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .min(200);
                        let repeat = params
                            .get("repeat")
                            .and_then(Value::as_u64)
                            .unwrap_or(1)
                            .clamp(1, 1000);
                        let result: Result<(), String> = match hit {
                            Some((true, _)) if kind == "hover" => Ok(()),
                            Some((true, _)) if kind == "pinch" => cx
                                .update_window(window, |_root, window, app| {
                                    draw_frame(window, app);
                                    dispatch_pointer_with_modifiers(
                                        window,
                                        app,
                                        modifiers,
                                        held_modifiers,
                                        |window, app| {
                                            window.dispatch_event(
                                                gpui::PlatformInput::Pinch(gpui::PinchEvent {
                                                    position,
                                                    delta: pinch_delta,
                                                    modifiers,
                                                    phase: touch_phase,
                                                }),
                                                app,
                                            );
                                        },
                                    );
                                    draw_frame(window, app);
                                })
                                .map_err(|error| error.to_string()),
                            Some((true, _)) => cx
                                .update_window(window, |_root, window, app| {
                                    draw_frame(window, app);
                                    dispatch_pointer_with_modifiers(
                                        window,
                                        app,
                                        modifiers,
                                        held_modifiers,
                                        |window, app| {
                                            if kind == "scroll" && !phased {
                                                // A wheel tick within the latching window of the
                                                // last one belongs to its sequence and stays with
                                                // its container. Each driver scroll is a separate
                                                // gesture, so a tick of the other delta kind that
                                                // moves nothing ends that sequence first.
                                                window.dispatch_event(
                                                    gpui::PlatformInput::Scroll(
                                                        gpui::ScrollEvent {
                                                            position,
                                                            delta: if lines {
                                                                gpui::ScrollDelta::Pixels(point(
                                                                    px(0.0),
                                                                    px(0.0),
                                                                ))
                                                            } else {
                                                                gpui::ScrollDelta::Lines(point(
                                                                    0.0, 0.0,
                                                                ))
                                                            },
                                                            modifiers,
                                                            touch_phase,
                                                            ..Default::default()
                                                        },
                                                    ),
                                                    app,
                                                );
                                            }
                                            window.dispatch_event(
                                                gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                                                    position,
                                                    delta: scroll_delta,
                                                    modifiers,
                                                    touch_phase,
                                                    ..Default::default()
                                                }),
                                                app,
                                            );
                                            a11y_active = window.is_a11y_active();
                                            // Delta k goes out `k * interval_ms` after the
                                            // first, whatever the frames in between cost, so
                                            // a gesture's speed does not depend on how
                                            // loaded the machine is.
                                            let first_sent = std::time::Instant::now();
                                            for step in 0..repeat {
                                                if step > 0 && interval_ms > 0 {
                                                    let due = first_sent
                                                        + std::time::Duration::from_millis(
                                                            interval_ms * step,
                                                        );
                                                    let now = std::time::Instant::now();
                                                    if due > now {
                                                        std::thread::sleep(due - now);
                                                    }
                                                }
                                                if step > 0 {
                                                    window.dispatch_event(
                                                        gpui::PlatformInput::Scroll(
                                                            gpui::ScrollEvent {
                                                                position,
                                                                delta: scroll_delta,
                                                                modifiers,
                                                                touch_phase,
                                                                ..Default::default()
                                                            },
                                                        ),
                                                        app,
                                                    );
                                                }
                                                let rendered_before = crate::node_view::RENDER_COUNT
                                                    .load(std::sync::atomic::Ordering::Relaxed);
                                                let started = std::time::Instant::now();
                                                draw_frame(window, app);
                                                draw_ms = started.elapsed().as_secs_f64() * 1000.0;
                                                rendered = crate::node_view::RENDER_COUNT
                                                    .load(std::sync::atomic::Ordering::Relaxed)
                                                    - rendered_before;
                                                rendered_total += rendered;
                                            }
                                        },
                                    );
                                })
                                .map_err(|error| error.to_string()),
                            Some((false, cover_tag)) => {
                                let cover = cover_tag
                                    .and_then(|cover_tag| {
                                        cx.update_entity(&store, |store, _| {
                                            store.tree.borrow().nodes.get(&cover_tag).map(|node| {
                                                format!("{} tag={cover_tag}", node.component)
                                            })
                                        })
                                    })
                                    .unwrap_or_else(|| "no hit target".to_owned());
                                Err(format!("{method} target tag {tag} is covered by {cover}"))
                            }
                            None => Err(preflight.err().map_or_else(
                                || "pointer preflight failed".to_owned(),
                                |error| error.to_string(),
                            )),
                        };
                        match result {
                            Ok(()) => json!({"dispatched": true, "drawMs": draw_ms, "renderedViews": rendered, "renderedViewsTotal": rendered_total, "a11yActive": a11y_active}),
                            Err(error) => json!({"error": error}),
                        }
                    }
                    Some(Err(error)) => json!({"error": error}),
                    None => json!({"error": format!("{method} requires a mounted tag")}),
                }
            }
            "mouseDown" | "mouseUp" | "mouseMove" => {
                let x = params.get("x").and_then(Value::as_f64);
                let y = params.get("y").and_then(Value::as_f64);
                let resolved_position = if let (Some(x), Some(y)) = (x, y) {
                    if !x.is_finite() || !y.is_finite() {
                        Err("Pointer coordinates must be finite".to_owned())
                    } else {
                        Ok(point(px(x as f32), px(y as f32)))
                    }
                } else if let Some(tag) = params.get("tag").and_then(Value::as_i64).map(|t| t as i32)
                {
                    cx.read_entity(&store, |store, cx| {
                        if let Some((position, _)) = crate::builtins::native_root::pointer_target(tag)
                        {
                            Ok(position)
                        } else {
                            node_frame(store, tag, cx)
                                .map(|frame| frame_center(frame, window_offset(store, tag, cx)))
                                .ok_or_else(|| format!("Pointer target tag {tag} is not mounted"))
                        }
                    })
                } else {
                    Err("Pointer command requires x and y or a mounted tag".to_owned())
                };
                match resolved_position {
                    Ok(position) => {
                        let button = match params.get("button").and_then(Value::as_str) {
                            Some("right") => gpui::MouseButton::Right,
                            Some("middle") => gpui::MouseButton::Middle,
                            Some("back") => gpui::MouseButton::Navigate(gpui::NavigationDirection::Back),
                            Some("forward") => gpui::MouseButton::Navigate(gpui::NavigationDirection::Forward),
                            _ => gpui::MouseButton::Left,
                        };
                        let held_modifiers = input_state.held_modifiers;
                        let modifiers = merge_modifiers(
                            modifiers_from_value(&params.get("modifiers").cloned().unwrap_or(Value::Null)),
                            held_modifiers,
                        );
                        // A button pressed by this driver stays held until it is
                        // released, so a move in between is a drag, as with a mouse.
                        match method {
                            "mouseDown" => input_state.held_button = Some(button),
                            "mouseUp" => input_state.held_button = None,
                            _ => {}
                        }
                        let held = input_state.held_button;
                        let event = match method {
                            "mouseDown" => gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                position,
                                button,
                                modifiers,
                                click_count: params
                                    .get("clickCount")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(1)
                                    .clamp(1, 3) as usize,
                                ..Default::default()
                            }),
                            "mouseUp" => gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                position,
                                button,
                                modifiers,
                                ..Default::default()
                            }),
                            _ => gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                position,
                                modifiers,
                                pressed_button: params
                                    .get("button")
                                    .and_then(Value::as_str)
                                    .map(|_| button)
                                    .or(held),
                                ..Default::default()
                            }),
                        };
                        cx.update_window(window, move |_, window, app| {
                            let clear = window.draw(app);
                            clear.clear(app);
                            dispatch_pointer_with_modifiers(
                                window,
                                app,
                                modifiers,
                                held_modifiers,
                                |window, app| {
                                    window.dispatch_event(event, app);
                                },
                            );
                            json!({"dispatched":true})
                        })
                        .unwrap_or_else(|error| json!({"error":error.to_string()}))
                    }
                    Err(error) => json!({"error": error}),
                }
            }
            "dragFiles" | "dropFiles" | "dragFilesExit" => {
                let x = params.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let y = params.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let position = point(px(x), px(y));
                let paths: Vec<std::path::PathBuf> = params
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(Value::as_str)
                            .map(std::path::PathBuf::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let method = method.to_owned();
                cx.update_window(window, move |_, window, app| {
                    draw_frame(window, app);
                    let mut send = |event: gpui::FileDropEvent| {
                        window.dispatch_event(gpui::PlatformInput::FileDrop(event), app);
                        draw_frame(window, app);
                    };
                    match method.as_str() {
                        "dragFiles" => {
                            if !paths.is_empty() {
                                send(gpui::FileDropEvent::Entered {
                                    position,
                                    paths: gpui::ExternalPaths(paths.into_iter().collect()),
                                });
                            }
                            send(gpui::FileDropEvent::Pending { position });
                        }
                        "dropFiles" => {
                            send(gpui::FileDropEvent::Submit { position });
                            #[cfg(target_os = "macos")]
                            send(gpui::FileDropEvent::Exited);
                            #[cfg(not(target_os = "macos"))]
                            send(gpui::FileDropEvent::Ended);
                        }
                        _ => {
                            send(gpui::FileDropEvent::Exited);
                            send(gpui::FileDropEvent::Ended);
                        }
                    }
                    json!({"dispatched": true})
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()}))
            }
            "focus" => {
                let target = params.get("tag").and_then(Value::as_i64).map(|t| t as i32);
                let (tree, focus_registry) = store.read_with(cx, |store, _| {
                    (store.tree.clone(), store.focus_registry.downgrade())
                });
                cx.update_window(window, move |_, window, app| {
                    match target.and_then(|tag| {
                        crate::node_tree::press_focus_handle(&tree, &focus_registry, tag, window, app)
                    }) {
                        Some(handle) => {
                            window.focus(&handle, app);
                            draw_frame(window, app);
                            json!({"focused": true})
                        }
                        None => json!({"error": "Target has no focusable ancestor"}),
                    }
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()}))
            },
            "modifiers" => {
                let next = modifiers_from_value(&params);
                let capslock = params
                    .get("capslock")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut held = input_state.held_modifiers;
                let dispatched = cx.update_window(window, move |_root, window, app| {
                    apply_modifiers(window, app, &mut held, next, capslock)
                });
                input_state.held_modifiers = next;
                dispatched.unwrap_or_else(|error| json!({"error": error.to_string()}))
            }
            "keyDown" => {
                let key = params.get("key").and_then(Value::as_str).unwrap_or("");
                let is_held = params
                    .get("isHeld")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let prefer_char = params
                    .get("preferCharacterInput")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut held = input_state.held_modifiers;
                match cx.update_window(window, move |_root, window, app| {
                    let result = apply_key_down(window, app, &mut held, key, is_held, prefer_char);
                    (result, held)
                }) {
                    Ok((Ok(reply), next_held)) => {
                        input_state.held_modifiers = next_held;
                        reply
                    }
                    Ok((Err(error), _)) => json!({"error": error}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            "keyUp" => {
                let key = params.get("key").and_then(Value::as_str).unwrap_or("");
                let mut held = input_state.held_modifiers;
                match cx.update_window(window, move |_root, window, app| {
                    let result = apply_key_up(window, app, &mut held, key);
                    (result, held)
                }) {
                    Ok((Ok(reply), next_held)) => {
                        input_state.held_modifiers = next_held;
                        reply
                    }
                    Ok((Err(error), _)) => json!({"error": error}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            "press" => {
                let key = params.get("key").and_then(Value::as_str).unwrap_or("");
                let held = input_state.held_modifiers;
                match cx.update_window(window, move |_root, window, app| {
                    apply_press(window, app, &held, key)
                }) {
                    Ok(Ok(())) => json!({"dispatched": true}),
                    Ok(Err(error)) => json!({"error": error}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            "ime" => {
                let tag = params.get("tag").and_then(Value::as_i64).unwrap_or(0) as i32;
                let steps = params
                    .get("steps")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let target = cx.update_entity(&store, |store, cx| {
                    if let Some((position, _)) = crate::builtins::native_root::pointer_target(tag) {
                        return Some(position);
                    }
                    if !takes_text(store.tree.borrow().nodes.get(&tag)?, cx) {
                        return None;
                    }
                    node_frame(store, tag, cx)
                        .map(|frame| frame_center(frame, window_offset(store, tag, cx)))
                });
                match target {
                    None => json!({"error": "ime requires a mounted, editable text input or interactive component"}),
                    Some(position) => {
                        let store = store.clone();
                        let result = cx.update_window(window, move |_root, window, app| {
                            draw_frame(window, app);
                            let focused = store
                                .read(app)
                                .tree
                                .borrow()
                                .nodes
                                .get(&tag)
                                .and_then(|node| node.accessibility_focus_handle())
                                .is_some_and(|handle| handle.is_focused(window));
                            if !focused {
                                window.dispatch_event(
                                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                        button: gpui::MouseButton::Left,
                                        position,
                                        ..Default::default()
                                    }),
                                    app,
                                );
                                window.dispatch_event(
                                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                        button: gpui::MouseButton::Left,
                                        position,
                                        ..Default::default()
                                    }),
                                    app,
                                );
                            }
                            draw_frame(window, app);
                            let mut all = true;
                            for step in &steps {
                                if let Some(text) = step.get("mark").and_then(Value::as_str) {
                                    all &= window.simulate_marked_text(text, app);
                                } else if let Some(text) =
                                    step.get("commit").and_then(Value::as_str)
                                {
                                    all &= window.simulate_committed_text(text, app);
                                }
                                draw_frame(window, app);
                            }
                            all
                        });
                        match result {
                            Ok(true) => json!({"composed": true}),
                            Ok(false) => json!({"error": "focused view has no text input handler"}),
                            Err(error) => json!({"error": error.to_string()}),
                        }
                    }
                }
            }
            "type" => {
                let target = cx.update_entity(&store, |store, cx| {
                    let tag = params.get("tag").and_then(Value::as_i64)? as i32;
                    if let Some((position, _)) = crate::builtins::native_root::pointer_target(tag) {
                        return Some(position);
                    }
                    if !takes_text(store.tree.borrow().nodes.get(&tag)?, cx) {
                        return None;
                    }
                    node_frame(store, tag, cx).map(|frame| {
                        frame_center(frame, window_offset(store, tag, cx))
                    })
                });
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                match target {
                    None => json!({"error": "type requires a mounted, editable TextInput or interactive component"}),
                    Some(position) => {
                        let tag = params.get("tag").and_then(Value::as_i64).unwrap_or(0) as i32;
                        let store = store.clone();
                        let dispatched = cx.update_window(window, move |_root, window, app| {
                            draw_frame(window, app);
                            let focused = store
                                .read(app)
                                .tree
                                .borrow()
                                .nodes
                                .get(&tag)
                                .and_then(|node| node.accessibility_focus_handle())
                                .is_some_and(|handle| handle.is_focused(window));
                            if !focused {
                                window.dispatch_event(
                                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                        button: gpui::MouseButton::Left,
                                        position,
                                        ..Default::default()
                                    }),
                                    app,
                                );
                                window.dispatch_event(
                                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                        button: gpui::MouseButton::Left,
                                        position,
                                        ..Default::default()
                                    }),
                                    app,
                                );
                            }
                            // Focusing can install a new InputHandler during
                            // paint. Native OS input arrives on a later turn;
                            // synthetic typing must complete that paint first.
                            draw_frame(window, app);
                            let keystroke = gpui::Keystroke {
                                modifiers: Default::default(),
                                key: "a".to_owned(),
                                key_char: Some(text),
                            };
                            trace_input_dispatch("input");
                            let handled = window.dispatch_keystroke(keystroke.clone(), app);
                            window.dispatch_event(
                                gpui::PlatformInput::KeyUp(gpui::KeyUpEvent { keystroke }),
                                app,
                            );
                            handled
                        });
                        match dispatched {
                            Ok(true) => json!({"typed": true}),
                            Ok(false) => json!({"error": "focused view has no text input handler"}),
                            Err(error) => json!({"error": error.to_string()}),
                        }
                    }
                }
            }
            "drag" => {
                let points = cx.update_entity(&store, |store, cx| {
                    let from_tag = params.get("fromTag").and_then(Value::as_i64)? as i32;
                    let to_tag = params.get("toTag").and_then(Value::as_i64)? as i32;
                    let from = node_frame(store, from_tag, cx)?;
                    let to = node_frame(store, to_tag, cx)?;
                    Some((
                        frame_center(from, window_offset(store, from_tag, cx)),
                        frame_center(to, window_offset(store, to_tag, cx)),
                    ))
                });
                match points {
                    None => json!({"error": "drag requires mounted source and destination tags"}),
                    Some((start, end)) => {
                        let from_tag = params
                            .get("fromTag")
                            .and_then(Value::as_i64)
                            .unwrap_or_default() as i32;
                        let preflight = cx.update_window(window, move |_root, window, app| {
                            draw_frame(window, app);
                            window.dispatch_event(
                                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                    position: start,
                                    pressed_button: None,
                                    ..Default::default()
                                }),
                                app,
                            );
                        });
                        if let Err(error) = preflight {
                            json!({"error": format!("drag pointer preflight failed: {error}")})
                        } else {
                            let hit = cx.read_entity(&store, |store, _| {
                                let chain = store.hovered.borrow().clone();
                                (chain.contains(&from_tag), chain.first().copied())
                            });
                            if !hit.0 {
                                let cover = hit
                                    .1
                                    .and_then(|cover_tag| {
                                        cx.update_entity(&store, |store, _| {
                                            store.tree.borrow().nodes.get(&cover_tag).map(|node| {
                                                format!("{} tag={cover_tag}", node.component)
                                            })
                                        })
                                    })
                                    .unwrap_or_else(|| "no hit target".to_owned());
                                json!({"error": format!("drag source tag {from_tag} is covered by {cover}")})
                            } else {
                                let steps = params
                                    .get("steps")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(8)
                                    .clamp(1, 120)
                                    as usize;
                                let duration_ms = if crate::animation_policy::animations_disabled()
                                {
                                    0
                                } else {
                                    params
                                        .get("duration")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(128)
                                        .min(10_000)
                                };
                                let down = cx.update_window(window, move |_root, window, app| {
                                    draw_frame(window, app);
                                    window.dispatch_event(
                                        gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                            button: gpui::MouseButton::Left,
                                            position: start,
                                            click_count: 1,
                                            ..Default::default()
                                        }),
                                        app,
                                    );
                                });
                                if let Err(error) = down {
                                    json!({"error": error.to_string()})
                                } else {
                                    cx.read_entity(&store, |store, _| store.host.clone())
                                        .on_render();
                                    wait_for_frame(window, cx, Duration::from_millis(16)).await;
                                    let mut failure = None;
                                    for step in 1..=steps {
                                        let progress = step as f32 / steps as f32;
                                        let position = point(
                                            px(f32::from(start.x)
                                                + (f32::from(end.x) - f32::from(start.x))
                                                    * progress),
                                            px(f32::from(start.y)
                                                + (f32::from(end.y) - f32::from(start.y))
                                                    * progress),
                                        );
                                        let moved =
                                            cx.update_window(window, move |_root, window, app| {
                                                draw_frame(window, app);
                                                window.dispatch_event(
                                                    gpui::PlatformInput::MouseMove(
                                                        gpui::MouseMoveEvent {
                                                            position,
                                                            pressed_button: Some(
                                                                gpui::MouseButton::Left,
                                                            ),
                                                            ..Default::default()
                                                        },
                                                    ),
                                                    app,
                                                );
                                                window.refresh();
                                            });
                                        if let Err(error) = moved {
                                            failure = Some(error.to_string());
                                            break;
                                        }
                                        cx.read_entity(&store, |store, _| store.host.clone())
                                            .on_render();
                                        cx.background_executor()
                                            .timer(Duration::from_millis(
                                                (duration_ms / steps as u64).max(16),
                                            ))
                                            .await;
                                    }
                                    let released =
                                        cx.update_window(window, move |_root, window, app| {
                                            window.dispatch_event(
                                                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                                                    button: gpui::MouseButton::Left,
                                                    position: end,
                                                    ..Default::default()
                                                }),
                                                app,
                                            );
                                        });
                                    match failure
                                        .or_else(|| released.err().map(|error| error.to_string()))
                                    {
                                        Some(error) => json!({"error": error}),
                                        None => json!({"dragged": true, "steps": steps}),
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "idleStatus" => {
                let ignore = ignore_sources(&params);
                let ignore_urls = ignore_url_patterns(&params);
                cx.update_entity(&store, |store, cx| {
                    idle_status(store, cx, &ignore, &ignore_urls, None)
                })
            }
            "waitForIdle" => {
                let ignore = ignore_sources(&params);
                let ignore_urls = ignore_url_patterns(&params);
                let timeout_ms = params
                    .get("timeout")
                    .and_then(Value::as_u64)
                    .unwrap_or(5_000)
                    .clamp(100, 30_000);
                let started = std::time::Instant::now();
                let mut stable_frames = 0u8;
                let mut status = json!({"idle": false, "stableFrames": 0});
                loop {
                    let remaining =
                        Duration::from_millis(timeout_ms).saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        break;
                    }
                    if !wait_for_frame(window, cx, remaining.min(Duration::from_millis(250))).await
                    {
                        continue;
                    }
                    let sources_idle = cx.update_entity(&store, |store, cx| {
                        idle_status(store, cx, &ignore, &ignore_urls, None)["idle"] == json!(true)
                    });
                    stable_frames = if sources_idle {
                        stable_frames.saturating_add(1).min(2)
                    } else {
                        0
                    };
                    status = cx.update_entity(&store, |store, cx| {
                        idle_status(store, cx, &ignore, &ignore_urls, Some(stable_frames))
                    });
                    if status.get("idle").and_then(Value::as_bool) == Some(true) {
                        break;
                    }
                }
                if status.get("idle").and_then(Value::as_bool) != Some(true) {
                    status = cx.update_entity(&store, |store, cx| {
                        idle_status(store, cx, &ignore, &ignore_urls, Some(stable_frames))
                    });
                    status["timeout"] = json!(true);
                }
                status
            }
            "screenshot" => {
                let path = std::env::temp_dir().join(format!(
                    "rn-gpui-test-{}-{}.png",
                    std::process::id(),
                    id.as_u64().unwrap_or(0)
                ));
                let tag = params
                    .get("tag")
                    .and_then(Value::as_i64)
                    .map(|tag| tag as i32);
                let (viewport, scale) = cx
                    .update_window(window, |_, window, _| {
                        let size = window.viewport_size();
                        (
                            RectF {
                                x: 0.0,
                                y: 0.0,
                                w: f32::from(size.width) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                                h: f32::from(size.height) / crate::desktop::zoom::get(crate::store::APP_SURFACE_ID),
                            },
                            window.scale_factor(),
                        )
                    })
                    .unwrap_or((
                        RectF {
                            x: 0.0,
                            y: 0.0,
                            w: 0.0,
                            h: 0.0,
                        },
                        1.0,
                    ));
                let frame = tag.and_then(|tag| {
                    cx.update_entity(&store, |store, cx| {
                        node_visible_frame(store, tag, viewport, cx)
                            .map(|frame| (frame, window_offset(store, tag, cx)))
                    })
                });
                let capture_started = Instant::now();
                // An element is drawn as its own device-pixel region of the
                // frame, not as the whole frame cropped afterwards.
                let captured = cx.update_window(window, |_root, window, app| {
                    draw_frame(window, app);
                    match frame {
                        Some((frame, offset)) => {
                            let size = window.viewport_size();
                            let (width, height) = (
                                (f32::from(size.width) * scale).round() as i32,
                                (f32::from(size.height) * scale).round() as i32,
                            );
                            match device_region(frame, offset, scale, width, height) {
                                Some((x, y, w, h)) => window
                                    .render_region_to_image(gpui::Bounds {
                                        origin: point(
                                            gpui::DevicePixels(x),
                                            gpui::DevicePixels(y),
                                        ),
                                        size: gpui::size(
                                            gpui::DevicePixels(w),
                                            gpui::DevicePixels(h),
                                        ),
                                    })
                                    .map(Some),
                                None => Ok(None),
                            }
                        }
                        None => window.render_to_image().map(Some),
                    }
                });
                if std::env::var_os("RN_GPUI_TEST_SCREENSHOT_TIMING").is_some() {
                    eprintln!(
                        "[rn-gpui-test] screenshot tag={:?} capture_ms={:.1}",
                        tag,
                        capture_started.elapsed().as_secs_f64() * 1000.0
                    );
                }
                match captured {
                    Ok(Ok(image)) => {
                        if tag.is_some() && frame.is_none() {
                            json!({"error": "screenshot target is not mounted or visible"})
                        } else {
                            match image {
                                None => json!({"error": "screenshot target has no visible pixels"}),
                                Some(image) => match image.save(&path) {
                                    Ok(()) => match std::fs::read(&path) {
                                        Ok(bytes) => {
                                            let _ = std::fs::remove_file(&path);
                                            json!({"png": base64::engine::general_purpose::STANDARD.encode(bytes)})
                                        }
                                        Err(error) => json!({"error": error.to_string()}),
                                    },
                                    Err(error) => json!({"error": error.to_string()}),
                                },
                            }
                        }
                    }
                    Ok(Err(error)) => json!({"error": error.to_string()}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            "getAppMenu" => cx.update(|cx| crate::desktop::app_menu::menu_json(cx)),
            "triggerMenuItem" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                cx.update(|cx| {
                    crate::desktop::app_menu::trigger_item(cx, &id);
                    json!({"triggered": id})
                })
            }
            "showDevMenu" => cx.update(|cx| {
                crate::desktop::dev_menu::show(cx);
                json!({"shown": true})
            }),
            "closeDevMenu" => cx.update(|cx| {
                crate::desktop::dev_menu::hide(cx);
                json!({"closed": true})
            }),
            "devMenuState" => cx.update(|cx| {
                let open = cx
                    .try_global::<crate::desktop::dev_menu::DevMenuPanelGlobal>()
                    .is_some_and(|panel| panel.0.borrow().is_some());
                let model = crate::desktop::dev_menu::menu_model(cx);
                json!({
                    "installed": crate::desktop::dev_menu::is_installed(cx),
                    "open": open,
                    "items": crate::desktop::context_menu::nodes_json(&model.items),
                })
            }),
            "getDevMenu" => cx.update(|cx| {
                let model = crate::desktop::dev_menu::menu_model(cx);
                json!({"items": crate::desktop::context_menu::nodes_json(&model.items)})
            }),
            "devMenuPerform" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                cx.update(|cx| {
                    crate::desktop::dev_menu::perform(cx, &id);
                    json!({"performed": id})
                })
            }
            "getPerfMonitor" => cx.update(|cx| crate::desktop::perf_monitor::metrics(cx)),
            "trayInstall" => cx.update(|cx| {
                let mut config = crate::desktop::tray::TrayConfig::default();
                if let Some(id) = params.get("id").and_then(Value::as_str) {
                    config.id = id.to_string();
                }
                if let Some(tooltip) = params.get("tooltip").and_then(Value::as_str) {
                    config.tooltip = Some(tooltip.to_string());
                }
                if let Some(component) = params.get("component").and_then(Value::as_str) {
                    config.component = Some(component.to_string());
                }
                if let Some(menu) = params.get("menu") {
                    match crate::desktop::menu_model::parse_menu(menu) {
                        Ok(menu) => config.menu = Some(menu),
                        Err(error) => return error.to_json_value(),
                    }
                }
                if let Some(quit) = params
                    .get("quitOnLastWindowClosed")
                    .and_then(Value::as_bool)
                {
                    config.quit_on_last_window_closed = quit;
                }
                if let Some(hide) = params.get("hideWindowOnClose").and_then(Value::as_bool) {
                    config.hide_window_on_close = hide;
                }
                crate::desktop::tray::install(cx, config)
                    .unwrap_or_else(|error| error.to_json_value())
            }),
            "trayState" => cx.update(|cx| crate::desktop::tray::state(cx)),
            "trayClick" => {
                let rect = crate::desktop::tray::TrayRect {
                    x: params.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                    y: params.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                    width: params.get("width").and_then(Value::as_f64).unwrap_or(24.0) as f32,
                    height: params.get("height").and_then(Value::as_f64).unwrap_or(24.0) as f32,
                };
                let button = match params.get("button").and_then(Value::as_str) {
                    Some("right") => crate::desktop::tray::TrayButton::Right,
                    Some("middle") => crate::desktop::tray::TrayButton::Middle,
                    _ => crate::desktop::tray::TrayButton::Left,
                };
                cx.update(|cx| {
                    crate::desktop::tray::handle_click(cx, rect, button);
                    crate::desktop::tray::state(cx)
                })
            }
            "trayHide" => cx.update(|cx| {
                crate::desktop::tray::hide_popover(cx);
                crate::desktop::tray::state(cx)
            }),
            "trayDestroy" => cx.update(|cx| {
                crate::desktop::tray::destroy(cx)
                    .unwrap_or_else(|error| error.to_json_value())
            }),
            "menuBarState" => cx.update(|cx| {
                json!({
                    "enabled": crate::desktop::gpui_menu::should_use_gpui_menu_bar(),
                    "inset": crate::desktop::gpui_menu::menu_bar_inset_for_window_id(
        crate::desktop::windows::MAIN_WINDOW_KEY,
    ),
                    "titles": crate::desktop::gpui_menu::menu_bar_entries(cx)
                        .into_iter()
                        .map(|(label, _)| label)
                        .collect::<Vec<_>>(),
                })
            }),
            "openMenuBarMenu" => {
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                cx.update(|cx| {
                    json!({"opened": crate::desktop::gpui_menu::open_menu_bar_menu(cx, &title)})
                })
            }
            "clipboardText" => cx.update(|cx| {
                json!({"text": cx.read_from_clipboard().and_then(|item| item.text())})
            }),
            "setClipboardText" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                cx.update(|cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    json!({"set": true})
                })
            }
            "clipboardImage" => cx.update(|cx| {
                match crate::builtins::clipboard::image::read_clipboard_image(
                    cx.read_from_clipboard().as_ref(),
                    None,
                ) {
                    Ok(Some(image)) => json!({
                        "hasImage": true,
                        "mimeType": image.mime_type,
                        "width": image.width,
                        "height": image.height,
                        "data": image.data,
                    }),
                    Ok(None) => json!({"hasImage": false}),
                    Err(error) => json!({"hasImage": false, "error": error}),
                }
            }),
            "setClipboardImage" => {
                let decoded = if let Some(base64) = params.get("base64").and_then(Value::as_str) {
                    crate::builtins::clipboard::image::decode_base64_image(base64)
                } else if let Some(path) = params.get("path").and_then(Value::as_str) {
                    std::fs::read(path)
                        .map_err(|error| format!("failed to read clipboard image file: {error}"))
                        .and_then(crate::builtins::clipboard::image::image_from_bytes)
                } else {
                    Err("setClipboardImage requires `base64` or `path`".to_string())
                };
                match decoded {
                    Ok(image) => {
                        let mime = image.format.mime_type();
                        let len = image.bytes.len();
                        cx.update(|cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image));
                            json!({"set": true, "mimeType": mime, "bytes": len})
                        })
                    }
                    Err(error) => json!({"set": false, "error": error}),
                }
            }
            "setClipboardFiles" => {
                let paths = params
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(std::path::PathBuf::from)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                if paths.is_empty() {
                    json!({"set": false, "error": "setClipboardFiles requires a non-empty `paths` array"})
                } else {
                    let count = paths.len();
                    cx.update(|cx| match write_clipboard_files(paths, text, cx) {
                        Ok(()) => json!({"set": true, "count": count}),
                        Err(error) => json!({"set": false, "error": error}),
                    })
                }
            }
            "contextMenuPresenter" => {
                cx.update(|cx| json!({"presenter": crate::desktop::context_menu::presenter_name(cx)}))
            }
            "gpuiMenuState" => cx.update(|cx| match crate::desktop::gpui_menu::MenuPopup::pending(cx) {
                Some((_window, items)) => json!({
                    "open": true,
                    "items": crate::desktop::context_menu::nodes_json(&items),
                }),
                None => json!({"open": false}),
            }),
            "selectGpuiMenuItem" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                cx.update(|cx| json!({"selected": crate::desktop::gpui_menu::MenuPopup::select(cx, &id)}))
            }
            "dismissGpuiMenu" => cx.update(|cx| {
                json!({"dismissed": crate::desktop::gpui_menu::MenuPopup::dismiss(cx)})
            }),
            "getContextMenu" => cx.update(|cx| {
                crate::desktop::context_menu::fake_model(cx).unwrap_or(Value::Null)
            }),
            "selectContextMenuItem" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                cx.update(|cx| {
                    json!({"selected": crate::desktop::context_menu::fake_select(cx, &id)})
                })
            }
            "dismissContextMenu" => cx.update(|cx| {
                json!({"dismissed": crate::desktop::context_menu::fake_dismiss(cx)})
            }),
            "windowClose" => {
                let key = params.get("windowId").and_then(Value::as_u64).unwrap_or(0) as u32;
                let force = params.get("force").and_then(Value::as_bool).unwrap_or(false);
                cx.update(|cx| {
                    crate::desktop::windows::close_window(cx, key, force)
                        .unwrap_or_else(|error| error.to_json_value())
                })
            }
            // What the window's close button does first when a Modal is shown.
            "modalCloseRequest" => cx
                .update_window(window, |_, window, app| {
                    json!({"handled": crate::desktop::windows::request_modal_close(window, app)})
                })
                .unwrap_or_else(|error| json!({"error": error.to_string()})),
            "osCloseWindow" => {
                let key = params.get("windowId").and_then(Value::as_u64).unwrap_or(0) as u32;
                cx.update(|cx| json!({"closed": crate::desktop::windows::os_close(cx, key)}))
            }
            "menuBarIcons" => json!({
                "titles": crate::desktop::app_menu::menu_bar_image_titles(),
            }),
            "appReopen" => cx.update(|cx| {
                crate::desktop::windows::reopen(cx);
                crate::desktop::windows::list_windows(cx).unwrap_or(Value::Null)
            }),
            // Stands in for the OS opening one of the app's URL schemes.
            "openUrl" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                crate::desktop::deep_link::handle_url(url);
                json!({"delivered": true})
            }
            #[cfg(target_os = "macos")]
            "shareOpen" => json!({
                "open": crate::builtins::share::mac::is_open(),
                "anchor": crate::builtins::share::mac::last_anchor()
                    .map(|(x, y, w, h, flipped)| json!({"x": x, "y": y, "width": w, "height": h, "flipped": flipped})),
            }),
            #[cfg(target_os = "macos")]
            "shareChoose" => {
                let name = params.get("service").and_then(Value::as_str);
                json!({"sent": crate::builtins::share::mac::simulate_choice(name)})
            }
            "alertState" => cx.update(|cx| {
                crate::builtins::alert::dialog::describe(cx).unwrap_or_else(|| {
                    #[cfg(target_os = "macos")]
                    {
                        crate::builtins::alert::mac::describe().unwrap_or(Value::Null)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Value::Null
                    }
                })
            }),
            "alertRespond" => {
                let button = params.get("button").and_then(Value::as_u64).unwrap_or(0) as usize;
                let texts: Vec<String> = params
                    .get("texts")
                    .and_then(Value::as_array)
                    .map(|texts| {
                        texts
                            .iter()
                            .filter_map(|text| text.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let responded = cx.update(|cx| {
                    if crate::builtins::alert::dialog::respond(cx, button, &texts) {
                        return true;
                    }
                    #[cfg(target_os = "macos")]
                    {
                        crate::builtins::alert::mac::respond(button, &texts)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        false
                    }
                });
                json!({ "responded": responded })
            }
            "alertEscape" => cx.update(|cx| {
                if crate::builtins::alert::dialog::press_escape(cx) {
                    return json!({"sent": true});
                }
                #[cfg(target_os = "macos")]
                {
                    json!({"sent": crate::builtins::alert::mac::press_escape()})
                }
                #[cfg(not(target_os = "macos"))]
                {
                    json!({"sent": false})
                }
            }),
            "listWindows" => cx.update(|cx| {
                crate::desktop::windows::list_windows(cx).unwrap_or(Value::Null)
            }),
            // One window's state, by the id `listWindows` gives it. The popover is
            // not the main window, so `getWindowBounds` cannot answer for it.
            "windowState" => {
                let key = params.get("windowId").and_then(Value::as_u64).unwrap_or(0) as u32;
                cx.update(|cx| {
                    let mut state = crate::desktop::windows::window_state(cx, key)
                        .unwrap_or_else(|error| error.to_json_value());
                    if let Some(object) = state.as_object_mut() {
                        object.insert(
                            "nativeFrame".to_string(),
                            crate::desktop::windows::native_frame_json(cx, key),
                        );
                    }
                    state
                })
            }
            _ => json!({"error": format!("unknown test-driver method: {method}")}),
        };

        if matches!(
            method,
            "click"
                | "hover"
                | "scroll"
                | "press"
                | "keyDown"
                | "keyUp"
                | "modifiers"
                | "type"
                | "mouseDown"
                | "mouseUp"
                | "mouseMove"
                | "drag"
        ) {
            cx.read_entity(&store, |store, _| store.host.clone())
                .on_render();
        }
        let _ = request
            .reply
            .send(json!({"jsonrpc":"2.0", "id": id, "result": result}));
    }
}

/// A forced draw does not run the compositor's frame callbacks, so this also
/// advances any host-driven screen transition.
fn draw_frame(window: &mut gpui::Window, app: &mut App) {
    let needs_clear = window.draw(app);
    needs_clear.clear(app);
    crate::events::flush_hover_retarget(window, app);
    if crate::accessibility::sync_modal_focus_if_needed(window, app) {
        let needs_clear = window.draw(app);
        needs_clear.clear(app);
    }
    let Some(store) = app.try_global::<crate::store::StoreGlobal>() else {
        return;
    };
    let store = store.0.clone();
    let (tree, transitioning): (_, Vec<i32>) = {
        let store = store.read(app);
        let tree = store.tree.clone();
        let tree_ref = tree.borrow();
        let mut tracked = store.transitioning.borrow_mut();
        tracked.retain(|tag| {
            tree_ref
                .nodes
                .get(tag)
                .is_some_and(|node| node.transition_active(app))
        });
        let tags: Vec<i32> = tracked.iter().copied().collect();
        drop(tree_ref);
        (tree, tags)
    };
    crate::node_tree::notify_tags(&tree, transitioning, app);
}

/// A window the driver can draw.
///
/// The handle the driver was started with is the main window's, and a test that
/// closes it leaves the handle dead: every draw then fails and a caller that
/// waits for frames spins until its timeout. The remaining windows are still
/// real, so fall back to one of them.
fn drawable_window(window: AnyWindowHandle, cx: &mut gpui::AsyncApp) -> Option<AnyWindowHandle> {
    if cx.update_window(window, |_, _, _| ()).is_ok() {
        return Some(window);
    }
    let windows = cx.update(|cx| {
        cx.try_global::<crate::desktop::windows::DesktopWindowsGlobal>()
            .map(|windows| {
                windows
                    .0
                    .keys()
                    .into_iter()
                    .filter_map(|key| windows.0.get(key).map(|entry| entry.handle))
                    .collect::<Vec<_>>()
            })
    })?;
    windows
        .into_iter()
        .find(|candidate| cx.update_window(*candidate, |_, _, _| ()).is_ok())
}

async fn wait_for_frame(
    window: AnyWindowHandle,
    cx: &mut gpui::AsyncApp,
    timeout: Duration,
) -> bool {
    let drawn = drawable_window(window, cx).is_some_and(|window| {
        cx.update_window(window, move |_root, window, app| {
            draw_frame(window, app);
            // A forced draw does not run the compositor's frame callbacks.
            // Deliver Fabric's EventBeat too, so buffered native events reach JS.
            let host = app
                .try_global::<crate::store::StoreGlobal>()
                .map(|store| store.0.read(app).host.clone());
            if let Some(host) = host {
                host.on_render();
            }
        })
        .is_ok()
    });
    if !drawn {
        // No window could be drawn: none is open yet, or it is in the middle of
        // an update. Callers retry in a loop, and returning at once never
        // yields the main thread, so the window could not open or finish its
        // update until their timeout ran out. Give the app a frame first.
        cx.background_executor()
            .timer(timeout.min(Duration::from_millis(16)))
            .await;
        return false;
    }

    // The pause after a forced draw lets JS answer the frame's events. A test
    // does not need a display's 16 ms for that: 4 ms halves the cost of every
    // idle wait. 1 ms was fast enough to let a scroll bar hover race ahead of
    // the thumb under load, so `RN_GPUI_TEST_FRAME_MS` stays an override.
    static FRAME_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let frame_ms = *FRAME_MS.get_or_init(|| {
        std::env::var("RN_GPUI_TEST_FRAME_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4)
    });
    let interval = timeout.min(Duration::from_millis(frame_ms));
    cx.background_executor().timer(interval).await;
    true
}

fn ignore_sources(params: &Value) -> Vec<String> {
    params
        .get("ignore")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn ignore_url_patterns(params: &Value) -> Vec<String> {
    params
        .get("ignoreUrls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .filter(|pattern| !pattern.contains('\n'))
        .collect()
}

fn idle_status(
    store: &ViewStore,
    cx: &gpui::App,
    ignore: &[String],
    ignore_urls: &[String],
    stable_frames: Option<u8>,
) -> Value {
    let mut busy = Vec::new();
    // SAFETY: these C++ probes take no pointers and only read counters.
    let js_tasks = unsafe { rn_gpui_pending_js_tasks() };
    if (js_tasks > 0 || unsafe { rn_gpui_reload_in_progress() })
        && !ignore.iter().any(|item| item == "js")
    {
        let mut detail = format!("{js_tasks} queued or running JS task(s)");
        if std::env::var_os("RN_GPUI_DEBUG_JS_TASKS").is_some() {
            let mut buffer = vec![0u8; 64 * 1024];
            // SAFETY: the buffer is valid for the capacity given, and the call
            // writes at most that many bytes.
            let length =
                unsafe { rn_gpui_pending_js_tasks_dump(buffer.as_mut_ptr(), buffer.len() as u64) }
                    as usize;
            buffer.truncate(length.min(buffer.len()));
            detail.push_str(":\n");
            detail.push_str(&String::from_utf8_lossy(&buffer));
        }
        busy.push(json!({"source":"js", "detail": detail}));
    }
    // SAFETY: these C++ probes take no pointers and only read counters.
    let native_animations = unsafe { rn_gpui_native_animations_active() };
    let pending_work = unsafe { rn_gpui_pending_work() };
    let frame_demand = unsafe { rn_gpui_frame_demand() };
    if (native_animations > 0 || pending_work > 0)
        && !ignore.iter().any(|item| item == "animations")
    {
        busy.push(
            json!({"source": "animations", "detail": format!("{native_animations} native animation driver(s), {pending_work} pending module work item(s), frame demand {frame_demand}")}),
        );
    }
    // SAFETY: the C++ probe takes no pointers and only reads its table.
    let promises = unsafe { rn_gpui_rust_promises_in_flight(1_000) };
    if promises > 0 && !ignore.iter().any(|item| item == "modules") {
        busy.push(json!({"source": "modules", "detail": format!("{promises} Rust module promise call(s) made in the last second and not settled")}));
    }
    if crate::builtins::native_slot::layouts_pending() && !ignore.iter().any(|item| item == "slots")
    {
        busy.push(json!({"source": "slots", "detail": "a native slot is waiting for its content to get its width"}));
    }
    if store.has_pending_resize() && !ignore.iter().any(|item| item == "resize") {
        busy.push(
            json!({"source": "resize", "detail": "a surface has a window size React has not been given yet"}),
        );
    }
    if crate::wheel::pending() && !ignore.iter().any(|item| item == "wheel") {
        busy.push(
            json!({"source": "wheel", "detail": "a wheel event is waiting for its JS handlers"}),
        );
    }
    if store.scrolled_at.get().is_some() && !ignore.iter().any(|item| item == "wheel") {
        busy.push(
            json!({"source": "wheel", "detail": "a scroll has not settled, so hover is not yet worked out"}),
        );
    }
    if store.frame_hook.gesture_is_active() && !ignore.iter().any(|item| item == "gestures") {
        busy.push(json!({"source": "gestures", "detail": "native pointer gesture is active"}));
    }
    let patterns = std::ffi::CString::new(ignore_urls.join("\n")).unwrap_or_default();
    // SAFETY: `patterns` is a NUL-terminated string that outlives the call; the other probe reads a counter.
    let http_requests = unsafe { rn_gpui_http_requests_not_ignored(patterns.as_ptr()) };
    let websocket_messages = unsafe { rn_gpui_websocket_messages_in_flight() };
    if (http_requests > 0 || websocket_messages > 0) && !ignore.iter().any(|item| item == "network")
    {
        busy.push(json!({"source": "network", "detail": format!("{http_requests} HTTP request(s), {websocket_messages} WebSocket message write(s) in flight after URL exclusions")}));
    }
    let image_loads = crate::image_loader::loads_in_flight();
    if image_loads > 0 && !ignore.iter().any(|item| item == "images") {
        busy.push(
            json!({"source": "images", "detail": format!("{image_loads} image load(s) in flight")}),
        );
    }
    // SAFETY: these C++ probes take no pointers and only read counters.
    let mount_batches = unsafe { rn_gpui_mount_batches_in_flight() };
    if mount_batches > 0 && !ignore.iter().any(|item| item == "mount") {
        busy.push(json!({"source": "mount", "detail": format!("{mount_batches} Fabric mount batch(es) queued for GPUI")}));
    }
    // SAFETY: these C++ probes take no pointers and only read counters.
    let pending_timers = unsafe { rn_gpui_pending_timers_due_within(1_500) };
    if pending_timers > 0 && !ignore.iter().any(|item| item == "timers") {
        let mut detail = format!("{pending_timers} one-shot timer(s) due within 1500 ms");
        let mut buffer = vec![0u8; 2048];
        // SAFETY: the buffer is valid for the capacity given, and the call
        // writes at most that many bytes.
        let length =
            unsafe { rn_gpui_pending_timers_dump(1_500, buffer.as_mut_ptr(), buffer.len() as u64) }
                as usize;
        buffer.truncate(length.min(buffer.len()));
        detail.push_str(":\n");
        detail.push_str(&String::from_utf8_lossy(&buffer));
        busy.push(json!({"source": "timers", "detail": detail}));
    }
    if !ignore.iter().any(|item| item == "animations") {
        let tree = store.tree.borrow();
        for (tag, node) in &tree.nodes {
            if node.transition_active(cx) {
                busy.push(
                    json!({"source": "animations", "detail": format!("transition on tag {tag}")}),
                );
            }
        }
    }
    let stable_count = stable_frames.unwrap_or(0);
    let stable = stable_count >= 2 || ignore.iter().any(|item| item == "frames");
    if stable_frames.is_some() && !stable {
        busy.push(
            json!({"source": "frames", "detail": format!("{stable_count}/2 stable GPUI frames")}),
        );
    }
    json!({
        "idle": busy.is_empty(),
        "stableFrames": stable_count,
        "busySources": busy,
        "trackedSources": ["frames", "animations", "gestures", "mount", "timers", "network", "images", "js", "slots", "resize"],
        "untrackedSources": []
    })
}

fn serve_socket(listener: TcpListener, token: String, tx: Sender<Request>) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else { break };
        let Ok(mut socket) = accept(stream) else {
            continue;
        };
        loop {
            let message = match socket.read() {
                Ok(Message::Text(text)) => text,
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(Message::Ping(data)) => {
                    let _ = socket.send(Message::Pong(data));
                    continue;
                }
                Ok(_) => continue,
            };
            let value: Value = match serde_json::from_str(&message) {
                Ok(value) => value,
                Err(error) => {
                    let _ = socket.send(Message::Text(
                        json!({"error": error.to_string()}).to_string().into(),
                    ));
                    continue;
                }
            };
            let id = value.get("id").cloned().unwrap_or(Value::Null);
            if value.pointer("/params/token").and_then(Value::as_str) != Some(&token) {
                let _ = socket.send(Message::Text(
                    json!({"jsonrpc":"2.0", "id": id,
                    "error": {"code": -32001, "message": "invalid test-driver token"}})
                    .to_string()
                    .into(),
                ));
                continue;
            }
            let (reply, response) = mpsc::sync_channel(1);
            if tx.send_blocking(Request { value, reply }).is_err() {
                break;
            }
            let Ok(response) = response.recv() else { break };
            if socket
                .send(Message::Text(response.to_string().into()))
                .is_err()
            {
                break;
            }
        }
    }
}

fn extension_props(node: &RNNode) -> Value {
    match node.extension_props() {
        Value::Null => Value::Object(serde_json::Map::new()),
        props => props.clone(),
    }
}

fn paragraph_text(node: &RNNode) -> String {
    if node.component == "TextInput" {
        return node.input().text.clone();
    }
    node.paragraph
        .as_deref()
        .map(crate::text::paragraph_plain_text)
        .unwrap_or_default()
}

pub(crate) fn node_frame(store: &ViewStore, tag: i32, _cx: &gpui::App) -> Option<RectF> {
    let tree = store.tree.borrow();
    let node = tree.nodes.get(&tag)?;
    let origin = node.absolute_origin();
    let (scale_x, scale_y) = node.cumulative_scale();
    let (x, y, w, h) = tree.transformed_bounds(
        tag,
        (
            f32::from(origin.x),
            f32::from(origin.y),
            node.frame.w * scale_x,
            node.frame.h * scale_y,
        ),
    );
    Some(RectF { x, y, w, h })
}

/// The GPUI menu bar is drawn inside the window (Linux by default), so the RN
/// surface starts below it: surface frames become window coordinates by adding
/// the inset. It is zero on platforms whose menu bar is native.
pub(crate) fn menu_bar_offset() -> f32 {
    crate::desktop::gpui_menu::menu_bar_inset_for_window_id(
        crate::desktop::windows::MAIN_WINDOW_KEY,
    )
}

/// Asks GPUI to start publishing accessibility data on Windows.
///
/// `gpui_windows` creates its AccessKit (UI Automation) adapter when the window
/// is built, but the adapter discards every tree update until a client requests
/// the tree: `a11y_tree_update` funnels through `Adapter::update_if_active`, and
/// activation happens in `handle_wm_getobject`, which only runs when Windows
/// sends the window `WM_GETOBJECT` on behalf of a UI Automation client. Without
/// that, `debug_a11y_tree_json()` has no tree and `a11yNode`/`a11yTree` report
/// "the native accessibility tree is unavailable".
///
/// Sending `WM_GETOBJECT` with `OBJID_CLIENT` is exactly what such a client
/// does, and it is what the macOS probe does in spirit by asking AppKit for
/// `accessibilityChildren`. The call is synchronous and handled on this (the
/// GPUI) thread.
///
/// Only compiled for the test driver: the message is otherwise a client's job.
///
/// The reply is discarded deliberately, and it is safe to: `UiaReturnRawElementProvider`
/// returns an `LRESULT`, not an owned reference. AccessKit keeps the provider
/// alive inside its own `Context` (the adapter's `State::Active`) and answers
/// later WM_GETOBJECT messages from it; the reference Windows takes on the
/// caller's behalf is released by the client that asked, through the standard
/// WM_GETOBJECT contract. There is nothing here to free or release.
///
/// It is sent once per window: `is_a11y_active()` is true forever after the
/// first successful activation, so resending it would only re-enter the window
/// procedure and make Windows hand out another provider reference for no gain.
#[cfg(all(target_os = "windows", feature = "test-driver"))]
fn activate_accessibility_probe(window: &gpui::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_GETOBJECT};
    // OBJID_CLIENT: the window's own accessibility tree, which is what
    // `AccessKit`'s `handle_wm_getobject` answers.
    const OBJID_CLIENT: isize = 0xFFFF_FFFCu32 as i32 as isize;
    if window.is_a11y_active() {
        return;
    }
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as *mut core::ffi::c_void;
    // SAFETY: `hwnd` is the live window handle taken from the window's raw handle.
    unsafe {
        SendMessageW(hwnd, WM_GETOBJECT, 0, OBJID_CLIENT);
    }
}

fn takes_text(node: &RNNode, cx: &App) -> bool {
    match &node.interactive {
        Some(component) => component.takes_text(cx),
        None => node.component == "TextInput" && node.input().editable,
    }
}

/// The window-space center of a surface-space frame. Pointer events dispatched
/// with it land on the node the frame names, not `menu_bar_offset()` above it.
fn frame_center(frame: RectF, offset: f32) -> gpui::Point<gpui::Pixels> {
    let zoom = crate::desktop::zoom::get(crate::store::APP_SURFACE_ID);
    point(
        px((frame.x + frame.w / 2.0) * zoom),
        px((frame.y + frame.h / 2.0) * zoom + offset),
    )
}

/// The inset to add to `tag`'s frame to get window coordinates: none for a
/// surface GPUI placed, whose frames are window coordinates already.
fn window_offset(store: &ViewStore, tag: i32, _cx: &gpui::App) -> f32 {
    match store.tree.borrow().nodes.get(&tag) {
        Some(node) if node.surface_is_placed() => 0.0,
        _ => menu_bar_offset(),
    }
}

pub(crate) fn node_visible_frame(
    store: &ViewStore,
    tag: i32,
    viewport: RectF,
    cx: &gpui::App,
) -> Option<RectF> {
    let mut visible = node_frame(store, tag, cx)?;
    let tree = store.tree.borrow();
    let node = tree.nodes.get(&tag)?;
    if node.view.display_none || node.view.opacity <= 0.0 || node.inherited.hides_subtree_self {
        return None;
    }
    visible = intersect(visible, viewport)?;

    let mut parent = node.parent;
    while let Some(ancestor_tag) = parent {
        let Some(ancestor) = tree.nodes.get(&ancestor_tag) else {
            break;
        };
        if ancestor.view.display_none
            || ancestor.view.opacity <= 0.0
            || ancestor.inherited.hides_subtree_self
        {
            return None;
        }
        if ancestor.view.overflow_hidden || ancestor.scroll.is_some() {
            let origin = ancestor.absolute_origin();
            let (scale_x, scale_y) = ancestor.cumulative_scale();
            let (x, y, w, h) = tree.transformed_bounds(
                ancestor_tag,
                (
                    f32::from(origin.x),
                    f32::from(origin.y),
                    ancestor.frame.w * scale_x,
                    ancestor.frame.h * scale_y,
                ),
            );
            visible = intersect(visible, RectF { x, y, w, h })?;
        }
        parent = ancestor.parent;
    }
    Some(visible)
}

fn intersect(frame: RectF, clip: RectF) -> Option<RectF> {
    let x = frame.x.max(clip.x);
    let y = frame.y.max(clip.y);
    let right = (frame.x + frame.w).min(clip.x + clip.w);
    let bottom = (frame.y + frame.h).min(clip.y + clip.h);
    (right > x && bottom > y).then_some(RectF {
        x,
        y,
        w: right - x,
        h: bottom - y,
    })
}

fn query_label(tree: &crate::node_tree::NodeTree, node: &RNNode) -> String {
    if !node.view.accessibility_label.is_empty() {
        return node.view.accessibility_label.clone();
    }
    let mut parts = Vec::new();
    let own_text = paragraph_text(node);
    if !own_text.is_empty() {
        if node.component == "TextInput" || node.children.is_empty() {
            return own_text;
        }
        parts.push(own_text);
    }
    let mut pending: Vec<i32> = node.children.iter().rev().copied().collect();
    let mut visited = std::collections::HashSet::new();
    while let Some(tag) = pending.pop() {
        if !visited.insert(tag) {
            continue;
        }
        if let Some(child) = tree.nodes.get(&tag) {
            if !child.view.accessibility_label.is_empty() {
                parts.push(child.view.accessibility_label.clone());
            } else {
                let text = paragraph_text(child);
                if !text.is_empty() && child.component != "TextInput" {
                    parts.push(text);
                }
                if child.component != "TextInput" {
                    pending.extend(child.children.iter().rev().copied());
                }
            }
        }
    }
    parts.join(" ")
}

fn query(store: &ViewStore, params: &Value, viewport: RectF, cx: &gpui::App) -> Value {
    let by = params.get("by").and_then(Value::as_str).unwrap_or("testID");
    let value = params.get("value").and_then(Value::as_str).unwrap_or("");
    let exact = params
        .get("exact")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let matching: Vec<(i32, String, String)> = {
        let tree = store.tree.borrow();
        tree.nodes
            .iter()
            .filter_map(|(&tag, node)| {
                if let Some(root) = params.get("within").and_then(Value::as_i64) {
                    let mut parent = node.parent;
                    let mut found = false;
                    while let Some(ancestor_tag) = parent {
                        if ancestor_tag == root as i32 {
                            found = true;
                            break;
                        }
                        parent = tree.nodes.get(&ancestor_tag).and_then(|n| n.parent);
                    }
                    if !found {
                        return None;
                    }
                }
                let text = paragraph_text(node);
                let label = query_label(&tree, node);
                let actual = match by {
                    "testID" => node.view.test_id.as_str(),
                    "text" => text.as_str(),
                    "role" => node.view.accessibility_role.as_str(),
                    "label" => label.as_str(),
                    _ => return None,
                };
                if actual.is_empty()
                    || !matches_query(actual, value, exact)
                    || (!name.is_empty() && !label.contains(name) && !text.contains(name))
                {
                    return None;
                }
                Some((tag, text, label))
            })
            .collect()
    };
    let mut items: Vec<Value> = matching
        .into_iter()
        .filter_map(|(tag, text, label)| {
            let frame = node_frame(store, tag, cx);
            let visible = node_visible_frame(store, tag, viewport, cx).is_some();
            let tree = store.tree.borrow();
            let node = tree.nodes.get(&tag)?;
            let frame = frame.unwrap_or(node.frame);
            Some(json!({"tag": tag, "component": node.component, "testID": node.view.test_id,
                "text": text, "role": node.view.accessibility_role, "label": label,
                "state": {"disabled": node.view.accessibility_disabled, "selected": node.view.accessibility_selected, "checked": match node.view.accessibility_checked { 1 => json!(false), 2 => json!(true), 3 => json!("mixed"), _ => Value::Null }},
                "frame": {"x": frame.x, "y": frame.y, "width": frame.w, "height": frame.h},
                "visible": visible,
                "enabled": !node.view.accessibility_disabled}))
        })
        .collect();
    items.extend(native_query(by, value, exact, name));
    json!(items)
}

fn matches_query(actual: &str, expected: &str, exact: bool) -> bool {
    if exact {
        actual == expected
    } else {
        actual.contains(expected)
    }
}

fn tree(store: &ViewStore, cx: &gpui::Context<ViewStore>) -> Value {
    let node_tree = store.tree.borrow();
    let children = store
        .roots
        .get(&store.primary_surface_id)
        .map(|root| {
            root.read(cx)
                .root_tags
                .iter()
                .filter_map(|tag| {
                    node_tree
                        .nodes
                        .get(tag)
                        .map(|node| tree_node(node, &node_tree, cx))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({"surface": store.primary_surface_id, "generation": instance_generation(), "children": children})
}

/// The color of each border side as ARGB, `0` for none.
fn border_colors_json(node: &RNNode) -> Value {
    let colors = node
        .resolved_state()
        .map_or(node.view.border_colors, |state| {
            state.border_colors(node.view.border_colors)
        });
    json!({"left": colors[0], "top": colors[1], "right": colors[2], "bottom": colors[3]})
}

/// The color of a node's text: the one a state style gives it, else its first
/// non-empty fragment's, as ARGB.
fn text_color(node: &RNNode) -> Value {
    if let Some(color) = node.state_text_color() {
        return json!(color);
    }
    node.paragraph
        .as_ref()
        .and_then(|paragraph| {
            paragraph
                .fragments
                .iter()
                .find(|fragment| !fragment.text.is_empty())
        })
        .map_or(Value::Null, |fragment| json!(fragment.color))
}

/// The background and opacity a node paints with, the state styles applied.
fn effective_background(node: &RNNode) -> u32 {
    node.resolved_state()
        .and_then(|state| state.background())
        .unwrap_or(node.view.background_color)
}

fn effective_opacity(node: &RNNode) -> f32 {
    node.resolved_state()
        .and_then(|state| state.opacity())
        .unwrap_or(node.view.opacity)
}

fn tree_node(
    node: &RNNode,
    tree: &crate::node_tree::NodeTree,
    cx: &gpui::Context<ViewStore>,
) -> Value {
    let mut children = node
        .children
        .iter()
        .filter_map(|child_tag| {
            tree.nodes
                .get(child_tag)
                .map(|child| tree_node(child, tree, cx))
        })
        .collect::<Vec<_>>();
    if node.component == crate::builtins::native_root::COMPONENT {
        let root = node
            .extension_props
            .get("rootId")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        children.extend(native_tree_json(root));
    }
    let interactive = node.component == "TextInput"
        || node.view.accessible
        || node.view.accessibility_responds_to_interaction
        || node.view.accessibility_has_tap_listener
        || node.focus_handle.is_some()
        || node.scroll.is_some();
    json!({"tag": node.tag, "component": node.component, "testID": node.view.test_id,
        "text": paragraph_text(node), "role": node.view.accessibility_role,
        "label": node.view.accessibility_label,
        "interactive": interactive,
        "state": {
            "disabled": node.view.accessibility_disabled,
            "selected": node.view.accessibility_selected,
            "checked": match node.view.accessibility_checked { 1 => json!(false), 2 => json!(true), 3 => json!("mixed"), _ => Value::Null },
            "expanded": if node.view.accessibility_expanded < 0 { Value::Null } else { json!(node.view.accessibility_expanded != 0) }
        },
        "backgroundColor": effective_background(node), "opacity": effective_opacity(node),
        "borderColors": border_colors_json(node), "textColor": text_color(node),
        "frame": [node.frame.x, node.frame.y, node.frame.w, node.frame.h],
        "contentSize": node.scroll.as_ref().map(|scroll| json!([scroll.content_size.0, scroll.content_size.1])).unwrap_or(Value::Null),
        "scrollOffset": [node.scroll_offset().x, node.scroll_offset().y],
        "scrollIndicatorShown": node.scroll_indicator_shown(cx),
        "intrinsicSize": node.intrinsic_size().map(|(width, height)| json!([width, height])).unwrap_or(Value::Null),
        "children": children})
}

/// The frame of an instance as the test driver reports frames: the window's
/// coordinates less the menu bar the surface starts below.
fn native_frame(bounds: Option<gpui::Bounds<gpui::Pixels>>) -> [f32; 4] {
    bounds.map_or([0.0; 4], |bounds| {
        [
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y) - menu_bar_offset(),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        ]
    })
}

fn native_text(props: &serde_json::Map<String, Value>, name: &str) -> String {
    props
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The instances of a native tree, nested as the tree is.
fn native_tree_json(root: u32) -> Vec<Value> {
    let infos = crate::builtins::native_root::instances(root);
    let by_tag: std::collections::HashMap<i32, usize> = infos
        .iter()
        .enumerate()
        .map(|(index, info)| (info.tag, index))
        .collect();
    fn build(
        infos: &[crate::builtins::native_root::InstanceInfo],
        by_tag: &std::collections::HashMap<i32, usize>,
        index: usize,
    ) -> Value {
        let info = &infos[index];
        let children: Vec<Value> = info
            .children
            .iter()
            .filter_map(|tag| by_tag.get(tag))
            .map(|child| build(infos, by_tag, *child))
            .collect();
        json!({
            "tag": info.tag,
            "component": info.type_name,
            "native": true,
            "testID": native_text(&info.props, "testID"),
            "text": native_text(&info.props, "text"),
            "role": native_text(&info.props, "accessibilityRole"),
            "label": native_text(&info.props, "accessibilityLabel"),
            "frame": native_frame(info.bounds),
            "children": children,
        })
    }
    infos
        .first()
        .map(|_| vec![build(&infos, &by_tag, 0)])
        .unwrap_or_default()
}

fn native_query(by: &str, value: &str, exact: bool, name: &str) -> Vec<Value> {
    let mut items = Vec::new();
    for root in crate::builtins::native_root::root_ids() {
        for info in crate::builtins::native_root::instances(root) {
            let text = native_text(&info.props, "text");
            let label = {
                let label = native_text(&info.props, "accessibilityLabel");
                if label.is_empty() {
                    text.clone()
                } else {
                    label
                }
            };
            let role = native_text(&info.props, "accessibilityRole");
            let test_id = native_text(&info.props, "testID");
            let actual = match by {
                "testID" => test_id.as_str(),
                "text" => text.as_str(),
                "role" => role.as_str(),
                "label" => label.as_str(),
                _ => continue,
            };
            if actual.is_empty()
                || !matches_query(actual, value, exact)
                || (!name.is_empty() && !label.contains(name) && !text.contains(name))
            {
                continue;
            }
            let frame = native_frame(info.bounds);
            items.push(json!({
                "tag": info.tag, "component": info.type_name, "testID": test_id,
                "text": text, "role": role, "label": label,
                "state": {"disabled": false, "selected": false, "checked": Value::Null},
                "frame": {"x": frame[0], "y": frame[1], "width": frame[2], "height": frame[3]},
                "visible": info.bounds.is_some(), "enabled": true,
            }));
        }
    }
    items
}

fn get_props(store: &ViewStore, params: &Value, cx: &gpui::Context<ViewStore>) -> Value {
    let Some(tag) = params
        .get("tag")
        .and_then(Value::as_i64)
        .map(|tag| tag as i32)
    else {
        return json!({"error": "getProps requires a tag"});
    };
    let tree = store.tree.borrow();
    let Some(node) = tree.nodes.get(&tag) else {
        return json!({"error": format!("tag {tag} is not mounted")});
    };
    let outline = node.resolved_state().map_or(
        (
            node.view.outline_color,
            node.view.outline_width,
            node.view.outline_offset,
        ),
        |state| {
            state.outline((
                node.view.outline_color,
                node.view.outline_width,
                node.view.outline_offset,
            ))
        },
    );
    let paragraph_fragments = node
        .paragraph
        .as_ref()
        .map(|paragraph| {
            paragraph
                .fragments
                .iter()
                .map(|fragment| {
                    json!({
                        "text": fragment.text,
                        "fontFamily": fragment.font_family,
                        "fontSize": fragment.font_size,
                        "fontWeight": fragment.font_weight,
                        "italic": fragment.italic,
                        "color": fragment.color,
                        "lineHeight": fragment.line_height,
                        "letterSpacing": fragment.letter_spacing,
                        "underline": fragment.underline,
                        "strikethrough": fragment.strikethrough,
                        "textTransform": fragment.text_transform,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({"tag": tag, "component": node.component, "testID": node.view.test_id,
        "accessibilityLabel": node.view.accessibility_label, "accessibilityRole": node.view.accessibility_role,
        "disabled": node.view.accessibility_disabled, "text": paragraph_text(node),
        "paragraphFragments": paragraph_fragments,
        "borderWidths": {"left": node.view.border_widths.left, "top": node.view.border_widths.top,
            "right": node.view.border_widths.right, "bottom": node.view.border_widths.bottom},
        "borderStyles": node.view.border_styles,
        "borderColors": border_colors_json(node),
        "borderRadii": {"topLeft": node.view.border_radii.tl, "topRight": node.view.border_radii.tr,
            "bottomRight": node.view.border_radii.br, "bottomLeft": node.view.border_radii.bl},
        "boxShadows": node.view.shadows.iter().map(|shadow| json!({
            "offsetX": shadow.dx, "offsetY": shadow.dy, "blurRadius": shadow.blur,
            "spreadDistance": shadow.spread, "color": shadow.color, "inset": shadow.inset,
        })).collect::<Vec<_>>(),
        "textColor": text_color(node),
        "textAlign": node.paragraph.as_ref().map(|paragraph| paragraph.text_align),
        "numberOfLines": node.paragraph.as_ref().map(|paragraph| paragraph.max_lines),
        "outlineColor": outline.0,
        "outlineOffset": outline.2,
        "outlineWidth": outline.1,
        "imageUri": extension_props(node).get("uri").cloned().unwrap_or(Value::Null),
        "imageResizeMode": extension_props(node).get("resizeMode").cloned().unwrap_or(Value::Null),
        "opacity":effective_opacity(node),"backgroundColor":effective_background(node),"baseBackgroundColor":node.view.background_color,"baseOpacity":node.view.opacity,"states":node.active_state_names(),"transform":node.view.transform,"renderCount":node.test_render_count(),
        "scrollStrategy": node.scroll_strategy_name(),
        "selection": if node.component == "TextInput" { json!({
            "start": node.input().text[..node.input().selection.start].encode_utf16().count(),
            "end": node.input().text[..node.input().selection.end].encode_utf16().count()
        }) } else { Value::Null },
        "inputScrollX": if node.component == "TextInput" { json!(node.input().scroll_x) } else { Value::Null },
        "frame": node_frame(store, tag, cx).map(|frame| json!({"x":frame.x,"y":frame.y,"width":frame.w,"height":frame.h}))})
}

/// The whole device pixels (x, y, width, height) an element's `frame`, shifted
/// down by `offset`, covers in a window of `width` x `height` device pixels, or
/// `None` when none are inside it.
fn device_region(
    frame: RectF,
    offset: f32,
    scale: f32,
    width: i32,
    height: i32,
) -> Option<(i32, i32, i32, i32)> {
    let (width, height) = (width.max(0) as u32, height.max(0) as u32);
    let x = ((frame.x * scale).floor().max(0.0) as u32).min(width);
    let y = (((frame.y + offset) * scale).floor().max(0.0) as u32).min(height);
    let right = (((frame.x + frame.w) * scale).ceil().max(0.0) as u32).min(width);
    let bottom = (((frame.y + offset + frame.h) * scale).ceil().max(0.0) as u32).min(height);
    if x >= right || y >= bottom {
        return None;
    }
    Some((x as i32, y as i32, (right - x) as i32, (bottom - y) as i32))
}

/// Serves one request as a client's would be, returning the reply.
#[cfg(test)]
pub(crate) fn serve_request(
    value: Value,
    store: Entity<ViewStore>,
    window: AnyWindowHandle,
    cx: &mut gpui::TestAppContext,
) -> Value {
    let (requests, received) = async_channel::unbounded();
    let (reply, response) = std::sync::mpsc::sync_channel(1);
    requests.try_send(Request { value, reply }).unwrap();
    cx.spawn(async move |mut cx| serve_commands(received, store, window, &mut cx).await)
        .detach();
    cx.run_until_parked();
    response.try_recv().unwrap()
}

#[cfg(test)]
mod tests {
    use super::{
        apply_key_down, apply_key_up, apply_modifiers, apply_press, device_region,
        focus_readout_for_store, intersect, matches_query, tree, LogRing, RectF,
    };
    use crate::{
        frame::FrameHook,
        host::Host,
        store::{OverlayHost, StoreGlobal, SurfaceRootView, ViewStore},
    };
    use gpui::{px, AppContext as _, Entity, TestAppContext};
    use rn_gpui_sys::ffi::{MountBatch, MountKind, MountOp, ParagraphFlat, ViewPropsFlat};

    fn test_mount_op(tag: i32, parent_tag: i32, component: &'static str) -> MountOp {
        MountOp {
            kind: MountKind::Create,
            tag,
            parent_tag,
            index: 0,
            component: component.into(),
            frame: RectF {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 40.0,
            },
            props_changed: true,
            view: ViewPropsFlat {
                opacity: 1.0,
                ..Default::default()
            },
            extension_props_json: String::new(),
            host_index: -1,
            host_props_handle: 0,
            host_emitter_handle: 0,
            host_changed: 0,
            host_changed_more: Vec::new(),
            has_paragraph: false,
            paragraph: ParagraphFlat::default(),
            layout_changed: false,
            layout_patch: 0,
        }
    }

    fn insert_op(tag: i32, parent_tag: i32, index: i32) -> MountOp {
        MountOp {
            kind: MountKind::Insert,
            tag,
            parent_tag,
            index,
            ..test_mount_op(tag, parent_tag, "View")
        }
    }

    fn setup_focused_view(cx: &mut TestAppContext) -> (Entity<ViewStore>, gpui::AnyWindowHandle) {
        let overlay_host = cx.new(|_| OverlayHost::new());
        let window = cx.open_window(gpui::size(px(300.0), px(200.0)), {
            let overlay_host = overlay_host.clone();
            move |_, _| SurfaceRootView::new(1).with_overlay_host(overlay_host)
        });
        let root = window.root(cx).expect("surface root exists");
        let any_window: gpui::AnyWindowHandle = window.into();
        let host = Host::test_stub();
        let frame_hook = FrameHook::new(host.clone());
        let store = cx.new(|cx| {
            ViewStore::new(
                host,
                any_window,
                frame_hook,
                overlay_host,
                crate::store::LayoutEventOwner::ShadowTree,
                cx,
            )
        });
        cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
        store.update(cx, |store, _| store.register_root(1, root));
        cx.update_window(any_window, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();

        let mut btn = test_mount_op(1, -1, "View");
        btn.view.focusable = true;
        btn.view.accessibility_responds_to_interaction = true;
        btn.view.test_id = "focus-target".to_string();
        btn.view.accessibility_role = "button".to_string();
        btn.view.accessibility_disabled = false;
        btn.view.accessibility_selected = true;
        btn.view.accessibility_checked = 2;

        store.update(cx, |store, cx| {
            store.apply_batch(
                MountBatch {
                    surface_id: 1,
                    ops: vec![btn, insert_op(1, -1, 0)],
                    ..Default::default()
                },
                cx,
            );
        });
        cx.update_window(any_window, |_, window, app| window.draw(app).clear(app))
            .unwrap();

        let handle = cx.read_entity(&store, |store, _| {
            store.tree.borrow().nodes[&1]
                .focus_handle
                .clone()
                .expect("focus handle")
        });
        cx.update_window(any_window, |_, window, app| {
            window.focus(&handle, app);
            window.draw(app).clear(app);
        })
        .unwrap();
        let _ = cx.read_entity(&store, |store, _| store.host.take_dispatched_events());
        (store, any_window)
    }

    #[gpui::test]
    fn keydown_press_and_keyup_hold_modifiers_across_events(cx: &mut TestAppContext) {
        let (store, window) = setup_focused_view(cx);
        let mut held = gpui::Modifiers::default();

        cx.update_window(window, |_, window, app| {
            apply_key_down(window, app, &mut held, "Control", false, false).unwrap();
            apply_press(window, app, &held, "Tab").unwrap();
            apply_key_up(window, app, &mut held, "Control").unwrap();
        })
        .unwrap();

        let events: Vec<(String, String, bool)> = cx
            .read_entity(&store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyDown" || ty == "topKeyUp")
            .map(|(_, ty, payload)| {
                (
                    ty,
                    payload["key"].as_str().unwrap_or_default().to_owned(),
                    payload["ctrlKey"].as_bool().unwrap_or_default(),
                )
            })
            .collect();

        assert_eq!(
            events,
            vec![
                ("topKeyDown".to_owned(), "Control".to_owned(), true),
                ("topKeyDown".to_owned(), "Tab".to_owned(), true),
                ("topKeyUp".to_owned(), "Tab".to_owned(), true),
                ("topKeyUp".to_owned(), "Control".to_owned(), false),
            ]
        );
        assert_eq!(held, gpui::Modifiers::default());
    }

    #[gpui::test]
    fn modifiers_and_non_modifier_keydown_keyup_dispatch_cleanly(cx: &mut TestAppContext) {
        let (store, window) = setup_focused_view(cx);
        let mut held = gpui::Modifiers::default();

        cx.update_window(window, |_, window, app| {
            apply_modifiers(
                window,
                app,
                &mut held,
                gpui::Modifiers {
                    shift: true,
                    alt: true,
                    ..Default::default()
                },
                false,
            );
            apply_key_down(window, app, &mut held, "a", false, false).unwrap();
            apply_key_up(window, app, &mut held, "a").unwrap();
            apply_modifiers(window, app, &mut held, gpui::Modifiers::default(), false);
        })
        .unwrap();

        let events: Vec<(String, String, bool, bool)> = cx
            .read_entity(&store, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, ty, _)| ty == "topKeyDown" || ty == "topKeyUp")
            .map(|(_, ty, payload)| {
                (
                    ty,
                    payload["key"].as_str().unwrap_or_default().to_owned(),
                    payload["shiftKey"].as_bool().unwrap_or_default(),
                    payload["altKey"].as_bool().unwrap_or_default(),
                )
            })
            .collect();

        assert_eq!(
            events,
            vec![
                ("topKeyDown".to_owned(), "Alt".to_owned(), true, true),
                ("topKeyDown".to_owned(), "Shift".to_owned(), true, true),
                ("topKeyDown".to_owned(), "A".to_owned(), true, true),
                ("topKeyUp".to_owned(), "A".to_owned(), true, true),
                ("topKeyUp".to_owned(), "Alt".to_owned(), false, false),
                ("topKeyUp".to_owned(), "Shift".to_owned(), false, false),
            ]
        );
    }

    #[gpui::test]
    fn pointer_commands_restore_held_modifiers_after_one_shot_override(cx: &mut TestAppContext) {
        let (_store, window) = setup_focused_view(cx);
        let held = gpui::Modifiers {
            control: true,
            ..Default::default()
        };
        let one_shot = gpui::Modifiers {
            control: true,
            shift: true,
            platform: true,
            ..Default::default()
        };
        let position = gpui::point(px(10.0), px(10.0));

        cx.update_window(window, |_, window, app| {
            let mut active = gpui::Modifiers::default();
            apply_modifiers(window, app, &mut active, held, false);
            assert_eq!(window.modifiers(), held);

            // Preflight MouseMove carrying held keeps held intact even if hit testing aborts.
            window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: held,
                    ..Default::default()
                }),
                app,
            );
            assert_eq!(window.modifiers(), held);

            // One-shot overrides on click, scroll, pinch, mouseDown, mouseUp, and mouseMove restore held.
            for event in [
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    position,
                    button: gpui::MouseButton::Left,
                    modifiers: one_shot,
                    click_count: 1,
                    ..Default::default()
                }),
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    position,
                    button: gpui::MouseButton::Left,
                    modifiers: one_shot,
                    click_count: 1,
                    ..Default::default()
                }),
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: one_shot,
                    ..Default::default()
                }),
                gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                    position,
                    delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(10.0))),
                    modifiers: one_shot,
                    touch_phase: gpui::TouchPhase::Moved,
                    ..Default::default()
                }),
                gpui::PlatformInput::Pinch(gpui::PinchEvent {
                    position,
                    delta: 0.1,
                    modifiers: one_shot,
                    phase: gpui::TouchPhase::Moved,
                }),
            ] {
                super::dispatch_pointer_with_modifiers(
                    window,
                    app,
                    one_shot,
                    held,
                    |window, app| {
                        window.dispatch_event(event, app);
                    },
                );
                assert_eq!(window.modifiers(), held);
            }
        })
        .unwrap();
    }

    #[gpui::test]
    fn tree_reports_state_and_focus_readout_reports_focused_tag(cx: &mut TestAppContext) {
        let (store, window) = setup_focused_view(cx);

        let tree_json = cx.update_entity(&store, |store, cx| tree(store, cx));
        let node = &tree_json["children"][0];
        assert_eq!(node["state"]["selected"], serde_json::json!(true));
        assert_eq!(node["state"]["checked"], serde_json::json!(true));
        assert_eq!(node["state"]["disabled"], serde_json::json!(false));
        assert_eq!(node["interactive"], serde_json::json!(true));

        let readout = cx
            .update_window(window, |_, window, cx| {
                focus_readout_for_store(&store, window, cx)
            })
            .unwrap();
        assert_eq!(readout["focusedTag"], serde_json::json!(1));
        assert_eq!(
            readout["focusedNode"]["testID"],
            serde_json::json!("focus-target")
        );
    }

    #[test]
    fn log_ring_captures_filters_bounds_and_clears() {
        let mut ring = LogRing::with_capacity(3);
        ring.push(100, "info", "rn_gpui", "boot");
        ring.push(101, "warn", "rn_gpui_sys", "slow frame");
        ring.push(102, "error", "rn_gpui_sys", "boom");
        ring.push(103, "info", "rn_gpui", "recovered");

        let all = ring.query(None, None, None, false);
        assert_eq!(all["dropped"], serde_json::json!(1));
        assert_eq!(all["nextSeq"], serde_json::json!(5));
        let entries = all["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["message"], serde_json::json!("slow frame"));

        let warn_plus = ring.query(Some(10), Some("warn"), None, false);
        assert_eq!(warn_plus["entries"].as_array().unwrap().len(), 2);

        let after = ring.query(None, None, Some(2), true);
        assert_eq!(after["entries"].as_array().unwrap().len(), 2);
        assert_eq!(
            ring.query(None, None, None, false)["entries"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn device_region_scales_to_whole_device_pixels_and_clamps() {
        let frame = RectF {
            x: 10.25,
            y: 4.0,
            w: 20.0,
            h: 10.5,
        };
        // 2x: x 20.5 -> 20, right 60.5 -> 61; y (4 + 1) * 2 = 10, bottom 31
        assert_eq!(
            device_region(frame, 1.0, 2.0, 200, 100),
            Some((20, 10, 41, 21))
        );
        // Clamped to the window.
        assert_eq!(
            device_region(frame, 0.0, 2.0, 30, 100),
            Some((20, 8, 10, 21))
        );
        // Outside it.
        assert_eq!(device_region(frame, 0.0, 2.0, 10, 100), None);
    }

    #[test]
    fn query_matching_supports_exact_and_substring_modes() {
        assert!(matches_query("Home title", "Home title", true));
        assert!(!matches_query("Home title", "Home", true));
        assert!(matches_query("Home title", "Home", false));
        assert!(!matches_query("Details", "Home", false));
    }

    #[test]
    fn screenshot_frame_is_clipped_to_viewport() {
        let frame = RectF {
            x: -4.0,
            y: 12.0,
            w: 20.0,
            h: 30.0,
        };
        let viewport = RectF {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 20.0,
        };

        let clipped = intersect(frame, viewport).expect("frame intersects viewport");
        assert_eq!(clipped.x, 0.0);
        assert_eq!(clipped.y, 12.0);
        assert_eq!(clipped.w, 10.0);
        assert_eq!(clipped.h, 8.0);
    }

    #[test]
    fn screenshot_frame_outside_clip_has_no_visible_pixels() {
        let frame = RectF {
            x: 20.0,
            y: 20.0,
            w: 5.0,
            h: 5.0,
        };
        let clip = RectF {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
        };

        assert!(intersect(frame, clip).is_none());
    }

    #[gpui::test]
    fn inline_attachment_a11y_and_query_label_strip_placeholder_and_recurse_children(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{paragraph_text, query_label};
        use crate::mount_harness::{apply_ops, op, store_with_root};
        use rn_gpui_sys::ffi::{MountKind, TextFragmentFlat};

        let store = store_with_root(cx);
        let mut ops = Vec::new();

        // 1. Attachment-only Button: View(10) -> Paragraph(11, [attachment]) -> View(12) -> Paragraph(13, "Switched from A to B")
        let mut btn = op(MountKind::Create, 10, -1, "View");
        btn.view.accessible = true;
        ops.push(btn);
        ops.push(op(MountKind::Insert, 10, 1, "View"));

        let mut outer_p = op(MountKind::Create, 11, -1, "Paragraph");
        outer_p.has_paragraph = true;
        outer_p.view.accessibility_native_id = "marker-title".to_string();
        outer_p.paragraph.fragments = vec![TextFragmentFlat {
            text: "\u{FFFC}".to_string(),
            is_attachment: true,
            attachment_width: 180.0,
            attachment_height: 16.0,
            font_size: 13.0,
            ..Default::default()
        }];
        ops.push(outer_p);
        ops.push(op(MountKind::Insert, 11, 10, "Paragraph"));

        ops.push(op(MountKind::Create, 12, -1, "View"));
        ops.push(op(MountKind::Insert, 12, 11, "View"));

        let mut inner_p = op(MountKind::Create, 13, -1, "Paragraph");
        inner_p.has_paragraph = true;
        inner_p.paragraph.fragments = vec![TextFragmentFlat {
            text: "Switched from A to B".to_string(),
            font_size: 13.0,
            ..Default::default()
        }];
        ops.push(inner_p);
        ops.push(op(MountKind::Insert, 13, 12, "Paragraph"));

        // 2. Target referencing outer_p via accessibilityLabelledBy.
        let mut labelled = op(MountKind::Create, 14, -1, "View");
        labelled.view.accessibility_labelled_by = vec!["marker-title".to_string()];
        ops.push(labelled);
        ops.push(op(MountKind::Insert, 14, 1, "View"));

        // 3. Mixed text + inline View containing nested text: View(20) -> Paragraph(21) -> View(22) -> Paragraph(23)
        let mut mixed_btn = op(MountKind::Create, 20, -1, "View");
        mixed_btn.view.accessible = true;
        ops.push(mixed_btn);
        ops.push(op(MountKind::Insert, 20, 1, "View"));

        let mut mixed_p = op(MountKind::Create, 21, -1, "Paragraph");
        mixed_p.has_paragraph = true;
        mixed_p.paragraph.fragments = vec![
            TextFragmentFlat {
                text: "before ".to_string(),
                font_size: 14.0,
                ..Default::default()
            },
            TextFragmentFlat {
                text: "\u{FFFC}".to_string(),
                is_attachment: true,
                attachment_width: 40.0,
                attachment_height: 16.0,
                font_size: 14.0,
                ..Default::default()
            },
            TextFragmentFlat {
                text: " after".to_string(),
                font_size: 14.0,
                ..Default::default()
            },
        ];
        ops.push(mixed_p);
        ops.push(op(MountKind::Insert, 21, 20, "Paragraph"));

        ops.push(op(MountKind::Create, 22, -1, "View"));
        ops.push(op(MountKind::Insert, 22, 21, "View"));

        let mut badge_p = op(MountKind::Create, 23, -1, "Paragraph");
        badge_p.has_paragraph = true;
        badge_p.paragraph.fragments = vec![TextFragmentFlat {
            text: "badge".to_string(),
            font_size: 12.0,
            ..Default::default()
        }];
        ops.push(badge_p);
        ops.push(op(MountKind::Insert, 23, 22, "Paragraph"));

        apply_ops(cx, &store, ops);

        cx.read(|cx| {
            let tree = store.read(cx).tree.borrow();

            let marker_group = tree.accessible_group_text(10);
            assert!(!marker_group.contains('\u{FFFC}'), "got {marker_group:?}");
            assert_eq!(marker_group, "Switched from A to B");

            let labelled_by = tree.accessibility_labelled_by_text(14);
            assert!(!labelled_by.contains('\u{FFFC}'), "got {labelled_by:?}");
            assert_eq!(labelled_by, "Switched from A to B");

            let marker_btn_label = query_label(&tree, &tree.nodes[&10]);
            assert!(
                !marker_btn_label.contains('\u{FFFC}'),
                "got {marker_btn_label:?}"
            );
            assert_eq!(marker_btn_label, "Switched from A to B");

            let marker_outer_label = query_label(&tree, &tree.nodes[&11]);
            assert!(
                !marker_outer_label.contains('\u{FFFC}'),
                "got {marker_outer_label:?}"
            );
            assert_eq!(marker_outer_label, "Switched from A to B");
            assert_eq!(paragraph_text(&tree.nodes[&11]), "");

            let mixed_group = tree.accessible_group_text(20);
            assert!(!mixed_group.contains('\u{FFFC}'), "got {mixed_group:?}");
            assert!(
                mixed_group.contains("before ")
                    && mixed_group.contains("after")
                    && mixed_group.contains("badge"),
                "got {mixed_group:?}"
            );

            let mixed_label = query_label(&tree, &tree.nodes[&20]);
            assert!(!mixed_label.contains('\u{FFFC}'), "got {mixed_label:?}");
            assert!(
                mixed_label.contains("before ")
                    && mixed_label.contains("after")
                    && mixed_label.contains("badge"),
                "got {mixed_label:?}"
            );
            assert_eq!(paragraph_text(&tree.nodes[&21]), "before  after");
        });
    }
}

/// The window as the compositor shows it, native views included, as PNG bytes
/// with its size in pixels.
#[cfg(target_os = "macos")]
fn composite_png(window: &gpui::Window) -> Result<(Vec<u8>, usize, usize), String> {
    crate::native_view::test_composite_png(window)
}

/// The window as the X server shows it: `XGetImage` includes the child windows
/// native views live in. Wayland offers no such read.
#[cfg(target_os = "linux")]
fn composite_png(window: &gpui::Window) -> Result<(Vec<u8>, usize, usize), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11_dl::xlib;

    let id = match HasWindowHandle::window_handle(window)
        .map_err(|error| error.to_string())?
        .as_raw()
    {
        RawWindowHandle::Xcb(handle) => u64::from(handle.window.get()),
        RawWindowHandle::Xlib(handle) => handle.window,
        _ => return Err("the window cannot be captured outside X11".into()),
    };
    let scale = window.scale_factor();
    let size = window.viewport_size();
    let (width, height) = (
        (f32::from(size.width) * scale).round() as u32,
        (f32::from(size.height) * scale).round() as u32,
    );
    let xlib = xlib::Xlib::open().map_err(|error| error.to_string())?;
    // SAFETY: the display is opened and closed here, the image is destroyed once, and its pixels are read within its own `bytes_per_line` and height.
    unsafe {
        let display = (xlib.XOpenDisplay)(std::ptr::null());
        if display.is_null() {
            return Err("could not open the X display".into());
        }
        let image = (xlib.XGetImage)(display, id, 0, 0, width, height, !0, xlib::ZPixmap);
        if image.is_null() {
            (xlib.XCloseDisplay)(display);
            return Err("XGetImage failed".into());
        }
        let (red, green, blue) = ((*image).red_mask, (*image).green_mask, (*image).blue_mask);
        let channel =
            |mask: u64, pixel: u64| -> u8 { ((pixel & mask) >> mask.trailing_zeros()) as u8 };
        let mut rgba = image::RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let pixel = ((xlib.XGetPixel)(image, x as i32, y as i32)) as u64;
                rgba.put_pixel(
                    x,
                    y,
                    image::Rgba([
                        channel(red, pixel),
                        channel(green, pixel),
                        channel(blue, pixel),
                        255,
                    ]),
                );
            }
        }
        (xlib.XDestroyImage)(image);
        (xlib.XCloseDisplay)(display);
        let mut png = std::io::Cursor::new(Vec::new());
        rgba.write_to(&mut png, image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
        Ok((png.into_inner(), width as usize, height as usize))
    }
}

/// The window as the desktop shows it, DirectComposition content included: the
/// screen is copied at the window's client rectangle, so the window must be on
/// screen and not covered.
#[cfg(target_os = "windows")]
fn composite_png(window: &gpui::Window) -> Result<(Vec<u8>, usize, usize), String> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;

    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window)
        .map_err(|error| error.to_string())?
        .as_raw()
    else {
        return Err("the window is not a Win32 window".into());
    };
    capture_client(handle.hwnd.get() as HWND)
}

#[cfg(target_os = "windows")]
fn window_hwnd(window: &gpui::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// Which window holds the foreground, the active state and the keyboard focus,
/// next to this process's window.
#[cfg(target_os = "windows")]
fn focus_readout(hwnd: isize) -> Value {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{GetActiveWindow, GetFocus},
        WindowsAndMessaging::GetForegroundWindow,
    };
    // SAFETY: the calls only read the calling thread's input state.
    let (foreground, active, focus) = unsafe {
        (
            GetForegroundWindow() as isize,
            GetActiveWindow() as isize,
            GetFocus() as isize,
        )
    };
    json!({
        "hwnd": hwnd,
        "foreground": foreground,
        "active": active,
        "focus": focus,
        "foregroundIsWindow": foreground == hwnd,
        "activeIsWindow": active == hwnd,
        "focusIsWindow": focus == hwnd,
    })
}

/// Takes the foreground for the window. A new process is refused it by
/// default, so an Alt key press, which Windows counts as input from the
/// process, comes first; the window is then raised above the others.
#[cfg(target_os = "windows")]
fn bring_to_front(hwnd: isize) {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_MENU},
        WindowsAndMessaging::{
            AllowSetForegroundWindow, SetForegroundWindow, SetWindowPos, ASFW_ANY, HWND_NOTOPMOST,
            HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE,
        },
    };
    let hwnd = hwnd as windows_sys::Win32::Foundation::HWND;
    // SAFETY: `hwnd` is the live handle of this process's window; the calls only
    // change its z-order and foreground state.
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
        keybd_event(VK_MENU as u8, 0, 0, 0);
        keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
        SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        SetForegroundWindow(hwnd);
    }
}

#[cfg(target_os = "windows")]
fn capture_client(
    hwnd: windows_sys::Win32::Foundation::HWND,
) -> Result<(Vec<u8>, usize, usize), String> {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Dwm::DwmFlush,
        Graphics::Gdi::{
            BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
            GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
            DIB_RGB_COLORS, SRCCOPY,
        },
        UI::WindowsAndMessaging::{
            GetClientRect, SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        },
    };
    // SAFETY: every GDI object created here is released before returning; the pixel buffer is the section's own memory, read within its width and height.
    unsafe {
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetClientRect(hwnd, &mut client);
        let (width, height) = (client.right - client.left, client.bottom - client.top);
        if width <= 0 || height <= 0 {
            return Err("the window has no client area".into());
        }
        // The screen is copied, so a window in front of this one (a console
        // another test left on the desktop) would be copied with it. Put this
        // one on top and let the compositor present it.
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        DwmFlush();
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(hwnd, &mut origin);
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let section = CreateDIBSection(
            screen,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        let previous = SelectObject(memory, section);
        let copied = BitBlt(
            memory,
            0,
            0,
            width,
            height,
            screen,
            origin.x,
            origin.y,
            SRCCOPY | CAPTUREBLT,
        );
        let result = if copied == 0 || bits.is_null() {
            Err("the screen could not be copied".to_string())
        } else {
            let bgra = std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
            let mut rgba = image::RgbaImage::new(width as u32, height as u32);
            for (pixel, source) in rgba.pixels_mut().zip(bgra.chunks_exact(4)) {
                *pixel = image::Rgba([source[2], source[1], source[0], 255]);
            }
            let mut png = std::io::Cursor::new(Vec::new());
            rgba.write_to(&mut png, image::ImageFormat::Png)
                .map(|()| (png.into_inner(), width as usize, height as usize))
                .map_err(|error| error.to_string())
        };
        SelectObject(memory, previous);
        DeleteObject(section);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);
        result
    }
}

/// Logs when an input event reaches the window, for latency measured from the
/// event rather than from the driver call that sent it (`RN_GPUI_MOUNT_TRACE`).
fn trace_input_dispatch(kind: &str) {
    if crate::bootstrap::mount_trace_enabled() {
        eprintln!(
            "[mount-trace] {kind} epoch_ms={:.3}",
            crate::bootstrap::epoch_ms()
        );
    }
}
