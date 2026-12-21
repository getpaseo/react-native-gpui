//! `Share`: the system share sheet on macOS and Windows, and a small dialog on
//! Linux, which has none: copy to the clipboard or send by email.

use rn_gpui_module::{ModuleError, ModuleThread};

use crate::builtins::main_thread::on_main;
use crate::builtins::rn_gpui_specs::{
    NativeGpuiShareEvents, NativeGpuiShareSpec, ShareItems, ShareResult,
};

#[cfg(target_os = "macos")]
pub(crate) mod mac;
#[cfg(target_os = "windows")]
pub(crate) mod win;

struct ShareModule;

/// What goes on the clipboard when there is no share sheet.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn clipboard_text(message: Option<&str>, url: Option<&str>) -> String {
    match (message, url) {
        (Some(message), Some(url)) if !message.contains(url) => format!("{message}\n{url}"),
        (Some(message), _) => message.to_string(),
        (None, Some(url)) => url.to_string(),
        (None, None) => String::new(),
    }
}

/// `mailto:` for the content, with the subject and body percent-encoded.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mailto(subject: Option<&str>, body: &str) -> String {
    fn encode(text: &str) -> String {
        let mut out = String::new();
        for byte in text.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(byte as char)
                }
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
        out
    }
    match subject {
        Some(subject) => format!("mailto:?subject={}&body={}", encode(subject), encode(body)),
        None => format!("mailto:?body={}", encode(body)),
    }
}

/// The window rectangle `(x, y, width, height)` of the node with this tag.
#[cfg(target_os = "macos")]
fn anchor_rect(cx: &gpui::App, tag: i32) -> Option<(f32, f32, f32, f32)> {
    let store = crate::store::store_from(cx)?;
    let tree = store.read(cx).tree.clone();
    let tree = tree.borrow();
    let node = tree.nodes.get(&tag)?;
    let origin = node.absolute_origin();
    let (scale_x, scale_y) = node.cumulative_scale();
    Some((
        f32::from(origin.x),
        f32::from(origin.y),
        node.frame.w * scale_x,
        node.frame.h * scale_y,
    ))
}

impl NativeGpuiShareSpec for ShareModule {
    const THREAD: ModuleThread = ModuleThread::Main;

    fn new(_events: NativeGpuiShareEvents) -> Self {
        Self
    }

    async fn share(&self, items: ShareItems) -> Result<ShareResult, ModuleError> {
        let (sender, receiver) = futures::channel::oneshot::channel::<Option<Option<String>>>();
        let sender = std::sync::Mutex::new(Some(sender));
        let message = items.message.clone();
        let url = items.url.clone();
        #[cfg(not(target_os = "macos"))]
        let subject = items.subject.clone();
        let anchor_tag = items.anchor.map(|tag| tag as i32);
        let _ = on_main(move |cx| {
            // `None` is a dismissal; `Some` is a share, with the activity if the
            // system names one.
            let finish = move |outcome: Option<Option<String>>| {
                if let Some(sender) = sender.lock().expect("share sender poisoned").take() {
                    let _ = sender.send(outcome);
                }
            };
            #[cfg(target_os = "macos")]
            {
                let window = cx
                    .try_global::<crate::store::StoreGlobal>()
                    .map(|store| store.0.clone())
                    .map(|store| store.read(cx).window);
                let anchor = anchor_tag.and_then(|tag| anchor_rect(cx, tag));
                let Some(window) = window else {
                    finish(None);
                    return;
                };
                // Present outside `AppCell` and `Window` borrows so AppKit menu
                // tracking or synchronous window delegate callbacks cannot
                // re-entrantly borrow GPUI.
                cx.spawn(async move |cx| {
                    let native = window
                        .update(cx, |_root, window, _cx| {
                            crate::desktop::platform_window::RetainedNsWindow::from_window(window)
                                .ok()
                        })
                        .ok()
                        .flatten();
                    let Some(native) = native else {
                        finish(None);
                        return;
                    };
                    mac::present(
                        native,
                        message,
                        url,
                        anchor,
                        Box::new(move |activity: Option<String>| finish(activity.map(Some))),
                    );
                })
                .detach();
            }
            #[cfg(target_os = "windows")]
            {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                use windows_sys::Win32::Foundation::HWND;
                use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
                let _ = anchor_tag;
                let window = cx
                    .try_global::<crate::store::StoreGlobal>()
                    .map(|store| store.0.clone())
                    .map(|store| store.read(cx).window);
                let Some(window) = window else {
                    finish(None);
                    return;
                };
                // Present outside `AppCell` and `Window` borrows so WinRT STA
                // message pumping during `ShowShareUIForWindow` cannot
                // re-entrantly borrow GPUI.
                cx.spawn(async move |cx| {
                    let hwnd = window
                        .update(cx, |_root, window, _cx| {
                            match HasWindowHandle::window_handle(window)
                                .map(|handle| handle.as_raw())
                            {
                                Ok(RawWindowHandle::Win32(handle)) => {
                                    let hwnd = handle.hwnd.get();
                                    // SAFETY: `IsWindow` validates any HWND value on the window's thread.
                                    (unsafe { IsWindow(hwnd as HWND) } != 0).then_some(hwnd)
                                }
                                _ => None,
                            }
                        })
                        .ok()
                        .flatten();
                    // Like Android's chooser, the share is reported as soon as Windows
                    // asks for the content; the UI gives no sign that it was dismissed.
                    let finish = std::sync::Arc::new(finish);
                    let shown = hwnd.is_some_and(|hwnd| {
                        let requested = finish.clone();
                        win::present(
                            hwnd,
                            subject.as_deref().unwrap_or("Share"),
                            message.as_deref(),
                            url.as_deref(),
                            move || requested(Some(None)),
                        )
                        .map_err(|error| log::warn!("share UI unavailable: {error}"))
                        .is_ok()
                    });
                    if !shown {
                        finish(None);
                    }
                })
                .detach();
            }
            #[cfg(target_os = "linux")]
            {
                let _ = anchor_tag;
                let text = clipboard_text(message.as_deref(), url.as_deref());
                let request = crate::builtins::alert::Request {
                    title: subject.clone().unwrap_or_else(|| "Share".to_string()),
                    message: Some(text.clone()).filter(|text| !text.is_empty()),
                    buttons: vec![
                        ("copy".to_string(), "Copy".to_string()),
                        ("email".to_string(), "Email".to_string()),
                        ("cancel".to_string(), "Cancel".to_string()),
                    ],
                    cancel: Some(2),
                    destructive: None,
                    preferred: Some(0),
                    cancelable: true,
                    input: crate::builtins::alert::Input::None,
                    default_value: String::new(),
                    dark: None,
                };
                crate::builtins::alert::dialog::present(
                    cx,
                    request,
                    Box::new(move |outcome| {
                        use crate::builtins::alert::Outcome;
                        let Outcome::Button { position, .. } = outcome else {
                            return finish(None);
                        };
                        crate::desktop::post_to_main(Box::new(move |cx: &mut gpui::App| {
                            match position {
                                0 => {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                                    finish(Some(Some("copy".to_string())));
                                }
                                1 => {
                                    cx.open_url(&mailto(subject.as_deref(), &text));
                                    finish(Some(Some("email".to_string())));
                                }
                                _ => finish(None),
                            }
                        }));
                    }),
                );
            }
        })
        .await?;
        let activity = receiver
            .await
            .map_err(|_| ModuleError::new("the share sheet was closed"))?;
        Ok(match activity {
            Some(activity_type) => ShareResult {
                action: "sharedAction".to_string(),
                activity_type,
            },
            None => ShareResult {
                action: "dismissedAction".to_string(),
                activity_type: None,
            },
        })
    }
}

pub fn register() {
    rn_gpui_module::register(crate::builtins::rn_gpui_specs::native_gpui_share_module::<
        ShareModule,
    >());
}

#[cfg(test)]
mod tests {
    use super::{clipboard_text, mailto};

    #[test]
    fn the_mail_link_encodes_the_subject_and_body() {
        assert_eq!(
            mailto(Some("A & B"), "hi\nhttps://x/?a=1"),
            "mailto:?subject=A%20%26%20B&body=hi%0Ahttps%3A%2F%2Fx%2F%3Fa%3D1"
        );
        assert_eq!(mailto(None, "é"), "mailto:?body=%C3%A9");
    }

    #[test]
    fn the_clipboard_gets_the_message_and_the_link_once() {
        assert_eq!(
            clipboard_text(Some("hi"), Some("https://x")),
            "hi\nhttps://x"
        );
        assert_eq!(
            clipboard_text(Some("see https://x"), Some("https://x")),
            "see https://x"
        );
        assert_eq!(clipboard_text(None, Some("https://x")), "https://x");
        assert_eq!(clipboard_text(Some("hi"), None), "hi");
    }
}
