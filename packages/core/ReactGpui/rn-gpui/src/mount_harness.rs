//! A mounted RN tree in a headless window, for tests that drive real input
//! through the nodes.

use crate::frame::FrameHook;
use crate::host::Host;
use crate::store::{
    LayoutEventOwner, OverlayHost, StoreGlobal, SurfaceRootView, ViewStore, APP_SURFACE_ID,
};
use gpui::{
    point, px, AppContext, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PlatformInput, TestAppContext,
};
use rn_gpui_sys::ffi::{MountBatch, MountKind, MountOp, ParagraphFlat, RectF, ViewPropsFlat};

pub(crate) fn op(kind: MountKind, tag: i32, parent_tag: i32, component: &'static str) -> MountOp {
    MountOp {
        kind,
        tag,
        parent_tag,
        index: 0,
        component: component.into(),
        frame: RectF {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 36.0,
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

pub(crate) fn apply_ops(
    cx: &mut TestAppContext,
    store: &gpui::Entity<ViewStore>,
    ops: Vec<MountOp>,
) {
    store.update(cx, |store, cx| {
        store.apply_batch(
            MountBatch {
                surface_id: APP_SURFACE_ID,
                ops,
                ..Default::default()
            },
            cx,
        );
    });
}

pub(crate) fn drag_events(
    cx: &mut TestAppContext,
    store: &gpui::Entity<ViewStore>,
) -> Vec<(i32, String)> {
    cx.run_until_parked();
    cx.read_entity(store, |s, _| s.host.take_dispatched_events())
        .into_iter()
        .filter(|(_, name, _)| name == "topScrollBeginDrag" || name == "topScrollEndDrag")
        .map(|(tag, name, _)| (tag, name))
        .collect()
}

pub(crate) fn view_op(
    tag: i32,
    parent: i32,
    index: i32,
    [x, y, w, h]: [f32; 4],
    change: impl FnOnce(&mut MountOp),
) -> [MountOp; 2] {
    let mut create = op(MountKind::Create, tag, -1, "View");
    create.frame = RectF { x, y, w, h };
    change(&mut create);
    let mut insert = op(MountKind::Insert, tag, parent, "View");
    insert.index = index;
    [create, insert]
}

pub(crate) fn take_events(
    cx: &mut TestAppContext,
    store: &gpui::Entity<ViewStore>,
) -> Vec<(i32, String, serde_json::Value)> {
    cx.run_until_parked();
    cx.read_entity(store, |store, _| store.host.take_dispatched_events())
}

pub(crate) fn take_device_json_events(
    cx: &mut TestAppContext,
    store: &gpui::Entity<ViewStore>,
) -> Vec<(String, serde_json::Value)> {
    cx.run_until_parked();
    cx.read_entity(store, |store, _| store.host.take_device_json_events())
}

pub(crate) fn store_with_root(cx: &mut TestAppContext) -> gpui::Entity<ViewStore> {
    crate::builtins::scrollview::register();
    let overlay_host = cx.new(|_| OverlayHost::new());
    let window = cx.open_window(gpui::size(px(200.0), px(100.0)), {
        let overlay_host = overlay_host.clone();
        move |_, _| SurfaceRootView::new(APP_SURFACE_ID).with_overlay_host(overlay_host)
    });
    let root = window.root(cx).expect("surface root exists");
    let host = Host::test_stub();
    let frame_hook = FrameHook::new(host.clone());
    let store = cx.new(|cx| {
        ViewStore::new(
            host,
            window,
            frame_hook,
            overlay_host,
            LayoutEventOwner::ShadowTree,
            cx,
        )
    });
    cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
    store.update(cx, |store, _| store.register_root(APP_SURFACE_ID, root));
    store
}

/// Real pointer events sent through the window, as the platform would.
pub(crate) struct Mouse {
    window: gpui::AnyWindowHandle,
}

impl Mouse {
    pub(crate) fn new(cx: &mut TestAppContext, store: &gpui::Entity<ViewStore>) -> Self {
        cx.update(|app| crate::text::install_measure_handler(app));
        Self {
            window: store.read_with(cx, |store, _| store.window),
        }
    }

    pub(crate) fn send(&self, cx: &mut TestAppContext, event: PlatformInput) {
        self.window
            .update(cx, |_, window, app| {
                window.draw(app).clear(app);
                window.dispatch_event(event, app);
            })
            .unwrap();
    }

    pub(crate) fn press(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.send(
            cx,
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: point(px(x), px(y)),
                click_count: 1,
                ..Default::default()
            }),
        );
    }

    pub(crate) fn right_press(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.send(
            cx,
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Right,
                position: point(px(x), px(y)),
                click_count: 1,
                ..Default::default()
            }),
        );
    }

    pub(crate) fn drag_to(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.send(
            cx,
            PlatformInput::MouseMove(MouseMoveEvent {
                position: point(px(x), px(y)),
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            }),
        );
    }

    pub(crate) fn release(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.send(
            cx,
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: point(px(x), px(y)),
                click_count: 1,
                ..Default::default()
            }),
        );
    }

    pub(crate) fn hover_to(&self, cx: &mut TestAppContext, x: f32, y: f32) {
        self.send(
            cx,
            PlatformInput::MouseMove(MouseMoveEvent {
                position: point(px(x), px(y)),
                pressed_button: None,
                ..Default::default()
            }),
        );
    }
}
