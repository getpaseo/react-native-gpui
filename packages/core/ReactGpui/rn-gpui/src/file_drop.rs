//! Files dragged onto the window from the operating system.
//!
//! gpui turns such a drag into a stream of pressed mouse moves and a mouse up,
//! with the paths attached to the active drag. The window's root reads the
//! paths in the capture phase, the node under the pointer says which view that
//! is, and the nearest view that takes files (`acceptsFiles`) gets the
//! `onDragEnter`, `onDragOver`, `onDragLeave` and `onDrop` events.

use crate::events::Target;
use crate::store::StoreGlobal;
use gpui::{App, Pixels, Point, Window};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DroppedFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub is_directory: bool,
}

impl DroppedFile {
    pub(crate) fn from_path(path: &Path) -> Self {
        let metadata = std::fs::metadata(path).ok();
        let is_directory = metadata.as_ref().is_some_and(|metadata| metadata.is_dir());
        Self {
            path: path.to_string_lossy().into_owned(),
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size: metadata
                .filter(|metadata| metadata.is_file())
                .map_or(0, |metadata| metadata.len()),
            mime: if is_directory {
                String::new()
            } else {
                mime_type(path).to_owned()
            },
            is_directory,
        }
    }

    fn json(&self) -> Value {
        json!({
            "path": self.path,
            "name": self.name,
            "size": self.size,
            "type": self.mime,
            "isDirectory": self.is_directory,
        })
    }
}

/// The media type for a file's extension, or an empty string when it has none
/// or is not a common one.
pub(crate) fn mime_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        Some("avif") => "image/avif",
        Some("tif" | "tiff") => "image/tiff",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("json") => "application/json",
        Some("txt") => "text/plain",
        Some("md" | "markdown") => "text/markdown",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs") => "text/javascript",
        Some("xml") => "application/xml",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "",
    }
}

struct Drag {
    window: gpui::WindowId,
    submitted: bool,
    paths: gpui::ExternalPaths,
    files: Vec<DroppedFile>,
    /// Whether the node under the pointer has reported for the move in progress.
    answered: bool,
    /// The view that takes the files the pointer is over.
    target: Option<i32>,
    /// The last node the pointer was over, for a leave sent after it moved off.
    last_target: Option<Target>,
    /// Where a drop landed, as the node under the pointer saw it.
    landing: Option<(Option<Target>, Point<Pixels>)>,
}

thread_local! {
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn active() -> bool {
    DRAG.with_borrow(Option::is_some)
}

fn owns(window: &Window) -> bool {
    DRAG.with_borrow(|slot| {
        slot.as_ref()
            .is_some_and(|d| d.window == window.window_handle().window_id())
    })
}

pub(crate) fn live(window: &mut Window, cx: &mut App) -> bool {
    if !owns(window) {
        return false;
    }
    if !cx.has_active_drag() {
        finish(window, cx);
        return false;
    }
    true
}

// GPUI translates Entered and Pending to pressed moves before capture.
// Only the typed drag listener can start a session.
pub(crate) fn moved(
    event: &gpui::DragMoveEvent<gpui::ExternalPaths>,
    window: &mut Window,
    cx: &mut App,
) {
    if event.event.pressed_button.is_none() {
        return;
    }
    let paths = event.drag(cx);
    let id = window.window_handle().window_id();
    let continuing = DRAG.with_borrow_mut(|slot| {
        let Some(drag) = slot else { return false };
        if drag.window != id || drag.submitted || &drag.paths != paths {
            return false;
        }
        drag.answered = false;
        true
    });
    if continuing {
        return;
    }
    let files = paths
        .paths()
        .iter()
        .map(|path| DroppedFile::from_path(path))
        .collect();
    let paths = paths.clone();
    finish(window, cx);
    DRAG.with_borrow_mut(|slot| {
        *slot = Some(Drag {
            window: id,
            paths,
            files,
            answered: false,
            target: None,
            last_target: None,
            landing: None,
            submitted: false,
        })
    });
}

pub(crate) fn install(window: &mut Window) {
    use gpui::{DispatchPhase::Capture, FileDropEvent, MouseUpEvent};
    window.on_mouse_event(|event: &FileDropEvent, phase, window, cx| {
        if phase == Capture && matches!(event, FileDropEvent::Exited | FileDropEvent::Ended) {
            cancel(window, cx);
        }
    });
    window.on_mouse_event(|_: &MouseUpEvent, phase, window, cx| {
        if phase == Capture && live(window, cx) {
            DRAG.with_borrow_mut(|slot| slot.as_mut().unwrap().submitted = true);
            // Nodes report the landing during bubble, which may stop before the root.
            window.defer(cx, |window, cx| {
                if owns(window)
                    && DRAG.with_borrow(|slot| slot.as_ref().is_some_and(|d| d.submitted))
                {
                    finish(window, cx);
                }
            });
        }
    });
}

pub(crate) fn cancel(window: &mut Window, cx: &mut App) {
    if owns(window) {
        cx.stop_active_drag(window);
        finish(window, cx);
    }
}

/// The node under the pointer, if any, says which views the pointer is over.
pub(crate) fn over(
    window: &mut Window,
    cx: &mut App,
    target: Option<&Target>,
    position: Point<Pixels>,
) {
    DRAG.with_borrow_mut(|drag| {
        if let Some(drag) = drag {
            drag.answered = true;
        }
    });
    retarget(window, cx, target, position, true);
}

/// The node under the pointer reports first, and the views around it after it,
/// so the first report is the one that counts.
pub(crate) fn landing(target: Option<Target>, position: Point<Pixels>) {
    DRAG.with_borrow_mut(|drag| {
        if let Some(drag) = drag {
            if drag.landing.is_none() {
                drag.landing = Some((target, position));
            }
        }
    });
}

/// A move that no node answered: the pointer is over nothing that takes files.
pub(crate) fn left_unanswered(window: &mut Window, cx: &mut App, position: Point<Pixels>) {
    let unanswered = DRAG.with_borrow(|drag| drag.as_ref().is_some_and(|drag| !drag.answered));
    if unanswered {
        retarget(window, cx, None, position, false);
    }
}

fn finish(window: &mut Window, cx: &mut App) {
    let Some(drag) = DRAG.with_borrow_mut(Option::take) else {
        return;
    };
    let (target, position) = drag
        .landing
        .unwrap_or((None, gpui::point(gpui::px(0.0), gpui::px(0.0))));
    let accepting = target
        .as_ref()
        .and_then(|target| accepting_view(cx, target));
    if drag.target != accepting {
        if let (Some(tag), Some(last)) = (drag.target, drag.last_target.as_ref()) {
            send(window, cx, "topDragLeave", tag, last, position, &drag.files);
        }
    }
    if let (Some(target), Some(tag)) = (&target, accepting) {
        send(window, cx, "topDrop", tag, target, position, &drag.files);
    }
    if drag.target.is_some() {
        crate::interaction::set_drag(None, cx);
    }
}

fn retarget(
    window: &mut Window,
    cx: &mut App,
    target: Option<&Target>,
    position: Point<Pixels>,
    over: bool,
) {
    let accepting = target.and_then(|target| accepting_view(cx, target));
    let (previous, files, last) = DRAG.with_borrow_mut(|drag| {
        let Some(drag) = drag else {
            return (None, Vec::new(), None);
        };
        let previous = std::mem::replace(&mut drag.target, accepting);
        let last = drag.last_target.clone();
        if let Some(target) = target {
            drag.last_target = Some(target.clone());
        }
        (previous, drag.files.clone(), last)
    });
    if previous != accepting {
        if let (Some(tag), Some(target)) = (previous, target.or(last.as_ref())) {
            send(window, cx, "topDragLeave", tag, target, position, &files);
        }
        if let (Some(tag), Some(target)) = (accepting, target) {
            send(window, cx, "topDragEnter", tag, target, position, &files);
        }
        crate::interaction::set_drag(accepting, cx);
    }
    if let (true, Some(tag), Some(target)) = (over, accepting, target) {
        send(window, cx, "topDragOver", tag, target, position, &files);
    }
}

/// The nearest view on the path, the hit view first, that takes files.
fn accepting_view(cx: &App, target: &Target) -> Option<i32> {
    let store = cx.try_global::<StoreGlobal>()?.0.read(cx);
    let tree = store.tree.borrow();
    target
        .chain
        .iter()
        .copied()
        .find(|tag| tree.nodes.get(tag).is_some_and(|node| node.accepts_files()))
}

fn send(
    window: &mut Window,
    cx: &mut App,
    name: &str,
    tag: i32,
    target: &Target,
    position: Point<Pixels>,
    files: &[DroppedFile],
) {
    let Some(store) = cx.try_global::<StoreGlobal>().map(|store| store.0.clone()) else {
        return;
    };
    let page = target.page(position);
    let local = target.local_position(page);
    let payload = json!({
        "target": tag,
        "x": f32::from(local.x),
        "y": f32::from(local.y),
        "pageX": f32::from(page.x),
        "pageY": f32::from(page.y),
        "files": files.iter().map(DroppedFile::json).collect::<Vec<_>>(),
    });
    let store = store.read(cx);
    store.host.dispatch_event(tag, name, &payload);
    store.frame_hook.arm(window);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_common_extension_has_a_media_type() {
        assert_eq!(mime_type(Path::new("/a/photo.JPG")), "image/jpeg");
        assert_eq!(mime_type(Path::new("notes.md")), "text/markdown");
        assert_eq!(mime_type(Path::new("archive")), "");
        assert_eq!(mime_type(Path::new("a.unknownext")), "");
    }

    #[test]
    fn a_file_reports_its_name_size_and_type() {
        let dir = std::env::temp_dir().join(format!("rn-gpui-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello.txt");
        std::fs::write(&file, b"hello").unwrap();
        let info = DroppedFile::from_path(&file);
        assert_eq!(info.name, "hello.txt");
        assert_eq!(info.size, 5);
        assert_eq!(info.mime, "text/plain");
        assert!(!info.is_directory);
        let folder = DroppedFile::from_path(&dir);
        assert!(folder.is_directory);
        assert_eq!(folder.size, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod external_file {
    use crate::mount_harness::{apply_ops, op, store_with_root, Mouse};
    use crate::store::ViewStore;
    use gpui::{
        point, px, AppContext, Entity, ExternalPaths, FileDropEvent::*, PlatformInput::FileDrop,
        TestAppContext,
    };
    use rn_gpui_sys::ffi::MountKind;

    fn zones(cx: &mut TestAppContext) -> (Mouse, Entity<ViewStore>) {
        let store = store_with_root(cx);
        let mut ops = Vec::new();
        for (tag, parent, x) in [(1, -1, 0.), (2, 1, 0.), (3, 1, 100.)] {
            let mut view = op(MountKind::Create, tag, -1, "View");
            view.frame.x = x;
            if tag == 1 {
                view.frame.w = 200.;
                view.frame.h = 100.;
            } else {
                view.view.accepts_files = true;
            }
            ops.push(view);
            ops.push(op(MountKind::Insert, tag, parent, "View"));
        }
        apply_ops(cx, &store, ops);
        (Mouse::new(cx, &store), store)
    }

    fn events(
        cx: &mut TestAppContext,
        store: &Entity<ViewStore>,
    ) -> Vec<(i32, String, serde_json::Value)> {
        cx.run_until_parked();
        cx.read_entity(store, |s, _| s.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, name, _)| name.starts_with("topDrag") || name == "topDrop")
            .collect()
    }

    fn enter(path: &str, x: f32) -> gpui::PlatformInput {
        FileDrop(Entered {
            position: point(px(x), px(10.)),
            paths: ExternalPaths([path.into()].into_iter().collect()),
        })
    }

    fn miss(mouse: &Mouse, cx: &mut TestAppContext) {
        let position = point(px(300.), px(10.));
        mouse.send(cx, enter("a.txt", 300.));
        mouse.send(cx, FileDrop(Pending { position }));
        mouse.send(cx, FileDrop(Submit { position }));
        mouse.send(cx, FileDrop(Exited));
    }

    #[gpui::test]
    fn missed_root_does_not_turn_hover_into_drag(cx: &mut TestAppContext) {
        let (mouse, store) = zones(cx);
        mouse.send(cx, enter("first.txt", 10.));
        mouse.send(
            cx,
            FileDrop(Submit {
                position: point(px(10.), px(10.)),
            }),
        );
        mouse.send(cx, FileDrop(Exited));
        assert_eq!(
            events(cx, &store)
                .iter()
                .filter(|(tag, n, _)| *tag == 2 && n == "topDrop")
                .count(),
            1
        );
        miss(&mouse, cx);
        cx.update(|app| assert!(!app.has_active_drag()));
        let active = super::active();
        mouse.hover_to(cx, 10., 10.);
        mouse.hover_to(cx, 110., 10.);
        let sent = events(cx, &store);
        assert!(
            !active && sent.is_empty(),
            "active={active}, events={sent:?}"
        );
    }

    #[gpui::test]
    fn submit_over_non_accepting_view_leaves(cx: &mut TestAppContext) {
        let (mouse, store) = zones(cx);
        mouse.send(cx, enter("a.txt", 10.));
        mouse.send(
            cx,
            FileDrop(Submit {
                position: point(px(10.), px(80.)),
            }),
        );
        mouse.send(cx, FileDrop(Exited));
        let sent = events(cx, &store);
        assert_eq!(
            sent.iter()
                .map(|(tag, n, _)| (*tag, n.as_str()))
                .collect::<Vec<_>>(),
            [(2, "topDragEnter"), (2, "topDragOver"), (2, "topDragLeave")]
        );
    }

    #[gpui::test]
    fn cancellation_outside_the_root_leaves_once(cx: &mut TestAppContext) {
        let (mouse, store) = zones(cx);
        for terminal in [Exited, Ended] {
            mouse.send(cx, enter("a.txt", 10.));
            mouse.send(
                cx,
                FileDrop(Pending {
                    position: point(px(300.), px(10.)),
                }),
            );
            mouse.send(cx, FileDrop(terminal));
            assert!(!super::active());
            cx.update(|app| assert!(!app.has_active_drag()));
            let sent = events(cx, &store);
            assert_eq!(
                sent.iter()
                    .filter(|(tag, n, _)| *tag == 2 && n == "topDragLeave")
                    .count(),
                1
            );
            assert!(!sent.iter().any(|(_, n, _)| n == "topDrop"));
        }
    }

    #[gpui::test]
    fn drag_after_key_press_reaches_drop_zone_without_mouse_move(cx: &mut TestAppContext) {
        let (mouse, store) = zones(cx);
        let position = point(px(10.), px(10.));
        mouse.send(
            cx,
            gpui::PlatformInput::KeyDown(gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("a").unwrap(),
                is_held: false,
                prefer_character_input: false,
            }),
        );
        mouse.send(cx, enter("first.txt", 10.));
        mouse.send(cx, FileDrop(Pending { position }));
        mouse.send(cx, FileDrop(Submit { position }));
        mouse.send(cx, FileDrop(Ended));
        let sent = events(cx, &store);
        assert_eq!(
            sent.iter()
                .map(|(tag, n, _)| (*tag, n.as_str()))
                .collect::<Vec<_>>(),
            [
                (2, "topDragEnter"),
                (2, "topDragOver"),
                (2, "topDragOver"),
                (2, "topDrop"),
            ],
            "{sent:?}"
        );
    }

    #[gpui::test]
    fn next_drop_has_only_its_own_files_and_target(cx: &mut TestAppContext) {
        let (mouse, store) = zones(cx);
        miss(&mouse, cx);
        mouse.press(cx, 10., 10.);
        mouse.release(cx, 10., 10.);
        mouse.send(cx, enter("b.txt", 110.));
        mouse.send(
            cx,
            FileDrop(Submit {
                position: point(px(110.), px(10.)),
            }),
        );
        mouse.send(cx, FileDrop(Ended));
        let sent = events(cx, &store);
        let drops: Vec<_> = sent.iter().filter(|(_, n, _)| n == "topDrop").collect();
        assert_eq!(drops.len(), 1, "{sent:?}");
        assert_eq!(drops[0].0, 3);
        assert_eq!(drops[0].2["files"].as_array().unwrap().len(), 1);
        assert_eq!(drops[0].2["files"][0]["path"], "b.txt");
    }
}
