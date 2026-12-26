use rn_gpui_module::{ModuleError, ModuleThread};

use crate::builtins::rn_gpui_specs::{NativeGpuiPointerDragEvents, NativeGpuiPointerDragSpec};

struct PointerDragModule;

fn enqueue_start(
    tag: Option<i32>,
    window_id: Option<i32>,
    enqueue: impl FnOnce(Box<dyn FnOnce(&mut gpui::App) + Send + 'static>),
) -> f64 {
    let session_id = crate::pointer_drag::next_session_id();
    enqueue(Box::new(move |cx| {
        crate::pointer_drag::start_from_app(cx, session_id, tag, window_id);
    }));
    session_id as f64
}

fn enqueue_stop(
    session_id: f64,
    enqueue: impl FnOnce(Box<dyn FnOnce(&mut gpui::App) + Send + 'static>),
) -> bool {
    if !session_id.is_finite() || session_id.fract() != 0.0 || session_id < 1.0 {
        return false;
    }
    let session_id = session_id as u64;
    enqueue(Box::new(move |cx| {
        crate::pointer_drag::stop(cx, session_id);
    }));
    true
}

impl NativeGpuiPointerDragSpec for PointerDragModule {
    const THREAD: ModuleThread = ModuleThread::Main;

    fn new(_events: NativeGpuiPointerDragEvents) -> Self {
        Self
    }

    fn start_pointer_drag(
        &self,
        tag: Option<i32>,
        window_id: Option<i32>,
    ) -> Result<f64, ModuleError> {
        Ok(enqueue_start(tag, window_id, crate::desktop::post_to_main))
    }

    fn stop_pointer_drag(&self, session_id: f64) -> Result<bool, ModuleError> {
        Ok(enqueue_stop(session_id, crate::desktop::post_to_main))
    }

    fn add_listener(&self, _event_name: String) {}

    fn remove_listeners(&self, _count: f64) {}
}

pub fn register() {
    rn_gpui_module::register(
        crate::builtins::rn_gpui_specs::native_gpui_pointer_drag_module::<PointerDragModule>(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mount_harness::{
        apply_ops, store_with_root, take_device_json_events, view_op, Mouse,
    };
    use crate::store::APP_SURFACE_ID;
    use gpui::TestAppContext;
    use rn_gpui_module::MethodKind;
    use std::collections::VecDeque;

    #[test]
    fn start_and_stop_are_both_single_hop_value_methods_and_reject_invalid_session_ids() {
        let descriptor =
            crate::builtins::rn_gpui_specs::native_gpui_pointer_drag_module::<PointerDragModule>();
        let start = descriptor
            .methods
            .iter()
            .find(|method| method.name == "startPointerDrag")
            .expect("startPointerDrag");
        let stop = descriptor
            .methods
            .iter()
            .find(|method| method.name == "stopPointerDrag")
            .expect("stopPointerDrag");
        assert_eq!(start.kind, MethodKind::Value);
        assert_eq!(stop.kind, MethodKind::Value);

        let mut queued = 0;
        for invalid in [0.0, -1.0, 1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!enqueue_stop(invalid, |_| queued += 1), "invalid={invalid}");
        }
        assert_eq!(queued, 0);
        assert!(enqueue_stop(42.0, |_| queued += 1));
        assert_eq!(queued, 1);
    }

    #[gpui::test]
    fn stop_then_start_preserves_fifo_order_without_spurious_replaced_or_lost(
        cx: &mut TestAppContext,
    ) {
        let store = store_with_root(cx);
        crate::desktop::gpui_menu::set_menu_bar_visible(APP_SURFACE_ID as u32, false);
        apply_ops(
            cx,
            &store,
            vec![
                view_op(1, -1, 0, [0.0, 0.0, 200.0, 100.0], |_| {}),
                view_op(2, 1, 0, [10.0, 10.0, 50.0, 40.0], |_| {}),
                view_op(3, 1, 1, [70.0, 10.0, 50.0, 40.0], |_| {}),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );
        let mouse = Mouse::new(cx, &store);
        let window = store.read_with(cx, |store, _| store.window);

        let mut queue: VecDeque<Box<dyn FnOnce(&mut gpui::App) + Send + 'static>> = VecDeque::new();
        let drain =
            |cx: &mut TestAppContext,
             queue: &mut VecDeque<Box<dyn FnOnce(&mut gpui::App) + Send + 'static>>| {
                while let Some(command) = queue.pop_front() {
                    cx.update(|app| command(app));
                }
            };

        mouse.press(cx, 20.0, 20.0);
        let id1 = enqueue_start(Some(2), Some(1), |cmd| queue.push_back(cmd));
        drain(cx, &mut queue);
        take_device_json_events(cx, &store);

        // Enqueue stop(id1) immediately followed by start(tag=3) onto the same FIFO channel.
        assert!(enqueue_stop(id1, |cmd| queue.push_back(cmd)));
        let id2 = enqueue_start(Some(3), Some(1), |cmd| queue.push_back(cmd));
        drain(cx, &mut queue);

        assert!(window
            .update(cx, |_, window, _| crate::pointer_drag::active_in(window))
            .unwrap());
        assert!(
            take_device_json_events(cx, &store).is_empty(),
            "FIFO stop-then-start must emit neither replaced nor lost"
        );

        mouse.drag_to(cx, 95.0, 35.0);
        mouse.release(cx, 95.0, 35.0);
        let events = take_device_json_events(cx, &store);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].0, "gpuiDesktop:pointerDragMove");
        assert_eq!(events[0].1["sessionId"], id2 as u64);
        assert_eq!(events[0].1["tag"], 3);
        assert_eq!(events[1].0, "gpuiDesktop:pointerDragUp");
        assert_eq!(events[1].1["sessionId"], id2 as u64);
    }
}
