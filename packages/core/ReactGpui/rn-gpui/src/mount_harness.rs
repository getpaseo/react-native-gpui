//! A mounted RN tree in a headless window, for tests that drive real input
//! through the nodes.

use crate::frame::FrameHook;
use crate::host::Host;
use crate::store::{
    LayoutEventOwner, OverlayHost, StoreGlobal, SurfaceRootView, ViewStore, APP_SURFACE_ID,
};
use gpui::{px, AppContext, TestAppContext};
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
    let store = cx.new(|_| {
        ViewStore::new(
            host,
            window,
            frame_hook,
            overlay_host,
            LayoutEventOwner::ShadowTree,
        )
    });
    cx.update(|cx| cx.set_global(StoreGlobal(store.clone())));
    store.update(cx, |store, _| store.register_root(APP_SURFACE_ID, root));
    store
}
