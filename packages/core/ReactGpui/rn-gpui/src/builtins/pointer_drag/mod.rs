use rn_gpui_module::{ModuleError, ModuleThread};

use crate::builtins::rn_gpui_specs::{NativeGpuiPointerDragEvents, NativeGpuiPointerDragSpec};

struct PointerDragModule;

impl NativeGpuiPointerDragSpec for PointerDragModule {
    const THREAD: ModuleThread = ModuleThread::Main;

    fn new(_events: NativeGpuiPointerDragEvents) -> Self {
        Self
    }

    fn start_pointer_drag(&self, tag: Option<i32>) -> Result<f64, ModuleError> {
        let session_id = crate::pointer_drag::next_session_id();
        crate::desktop::post_to_main(Box::new(move |cx| {
            crate::pointer_drag::start_from_app(cx, session_id, tag);
        }));
        Ok(session_id as f64)
    }

    fn stop_pointer_drag(&self, session_id: Option<f64>) {
        let session_id = match session_id {
            None => None,
            Some(id) if id.is_finite() && id >= 1.0 => Some(id as u64),
            Some(_) => return,
        };
        crate::desktop::post_to_main(Box::new(move |cx| {
            crate::pointer_drag::stop(cx, session_id);
        }));
    }

    fn add_listener(&self, _event_name: String) {}

    fn remove_listeners(&self, _count: f64) {}
}

pub fn register() {
    rn_gpui_module::register(
        crate::builtins::rn_gpui_specs::native_gpui_pointer_drag_module::<PointerDragModule>(),
    );
}
