use futures::channel::oneshot;
use rn_gpui_module::{ModuleError, ModuleThread};

use crate::builtins::main_thread::on_main;
use crate::builtins::rn_gpui_specs::{
    CapturePerfTraceOptions, LocalInspectorStatus, NativeGpuiDevToolsEvents,
    NativeGpuiDevToolsSpec, PerfTraceResult, StartInspectorOptions,
};
use crate::desktop::{local_inspector, perf_trace};

struct DevToolsModule;

fn inspector_status(status: local_inspector::LocalInspectorStatus) -> LocalInspectorStatus {
    LocalInspectorStatus {
        running: status.running,
        supported: status.supported,
        port: status.port.map(f64::from),
        ws_url: status.ws_url,
        devtools_url: status.devtools_url,
        json_url: status.json_url,
        client_count: status.client_count as f64,
    }
}

fn trace_result(result: perf_trace::PerfTraceResult) -> PerfTraceResult {
    PerfTraceResult {
        dir: result.dir,
        js_profile_path: result.js_profile_path,
        native_frames_path: result.native_frames_path,
        chrome_trace_path: result.chrome_trace_path,
        duration_ms: result.duration_ms,
        frame_count: result.frame_count as f64,
        late_frames: result.late_frames as f64,
        max_draw_ms: result.max_draw_ms,
        reloaded: result.reloaded,
    }
}

fn parse_port(port: Option<f64>) -> Result<Option<u16>, ModuleError> {
    let Some(port) = port else {
        return Ok(None);
    };
    if !port.is_finite() || port.fract() != 0.0 || !(0.0..=65535.0).contains(&port) {
        return Err(ModuleError::new(
            "port must be an integer between 0 and 65535",
        ));
    }
    Ok(Some(port as u16))
}

fn parse_duration_ms(duration_ms: Option<f64>) -> Result<u64, ModuleError> {
    let Some(duration_ms) = duration_ms else {
        return Ok(perf_trace::DEFAULT_DURATION_MS);
    };
    if !duration_ms.is_finite()
        || duration_ms <= 0.0
        || duration_ms > perf_trace::MAX_DURATION_MS as f64
    {
        return Err(ModuleError::new(format!(
            "durationMs must be a positive finite number up to {} ms",
            perf_trace::MAX_DURATION_MS
        )));
    }
    let ms = duration_ms.round().max(1.0) as u64;
    if ms > perf_trace::MAX_DURATION_MS
        || std::time::Instant::now()
            .checked_add(std::time::Duration::from_millis(ms))
            .is_none()
    {
        return Err(ModuleError::new(format!(
            "durationMs must be a positive finite number up to {} ms",
            perf_trace::MAX_DURATION_MS
        )));
    }
    Ok(ms)
}

impl NativeGpuiDevToolsSpec for DevToolsModule {
    const THREAD: ModuleThread = ModuleThread::Main;

    fn new(_events: NativeGpuiDevToolsEvents) -> Self {
        Self
    }

    async fn get_inspector_status(&self) -> Result<LocalInspectorStatus, ModuleError> {
        Ok(inspector_status(local_inspector::status()))
    }

    async fn start_inspector(
        &self,
        options: StartInspectorOptions,
    ) -> Result<LocalInspectorStatus, ModuleError> {
        let port = parse_port(options.port)?;
        let status = on_main(move |cx| local_inspector::start(cx, port))
            .await?
            .map_err(ModuleError::new)?;
        Ok(inspector_status(status))
    }

    async fn stop_inspector(&self) -> Result<LocalInspectorStatus, ModuleError> {
        let status = on_main(local_inspector::stop).await?;
        Ok(inspector_status(status))
    }

    async fn capture_perf_trace(
        &self,
        options: CapturePerfTraceOptions,
    ) -> Result<PerfTraceResult, ModuleError> {
        let duration_ms = parse_duration_ms(options.duration_ms)?;
        let (tx, rx) = oneshot::channel();
        on_main(move |cx| perf_trace::capture_for_api(cx, duration_ms, tx)).await?;
        let result = rx
            .await
            .map_err(|_| ModuleError::new("performance trace capture was cancelled"))?
            .map_err(ModuleError::new)?;
        Ok(trace_result(result))
    }

    async fn open_traces_folder(&self) -> Result<(), ModuleError> {
        on_main(perf_trace::open_traces_folder)
            .await?
            .map_err(ModuleError::new)
    }

    fn add_listener(&self, _event_name: String) {}

    fn remove_listeners(&self, _count: f64) {}
}

pub fn register() {
    rn_gpui_module::register(
        crate::builtins::rn_gpui_specs::native_gpui_dev_tools_module::<DevToolsModule>(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_validation_accepts_valid_ports_and_rejects_invalid_ones() {
        assert_eq!(parse_port(None).unwrap(), None);
        assert_eq!(parse_port(Some(0.0)).unwrap(), Some(0));
        assert_eq!(parse_port(Some(9229.0)).unwrap(), Some(9229));
        assert_eq!(parse_port(Some(65535.0)).unwrap(), Some(65535));
        assert!(parse_port(Some(-1.0)).is_err());
        assert!(parse_port(Some(65536.0)).is_err());
        assert!(parse_port(Some(9229.5)).is_err());
        assert!(parse_port(Some(f64::NAN)).is_err());
        assert!(parse_port(Some(f64::INFINITY)).is_err());
    }

    #[test]
    fn duration_validation_defaults_to_5s_and_enforces_bounds() {
        assert_eq!(parse_duration_ms(None).unwrap(), 5_000);
        assert_eq!(parse_duration_ms(Some(1000.0)).unwrap(), 1_000);
        assert_eq!(
            parse_duration_ms(Some(perf_trace::MAX_DURATION_MS as f64)).unwrap(),
            perf_trace::MAX_DURATION_MS
        );
        assert!(parse_duration_ms(Some((perf_trace::MAX_DURATION_MS + 1) as f64)).is_err());
        assert!(parse_duration_ms(Some(1e16)).is_err());
        assert!(parse_duration_ms(Some(u64::MAX as f64)).is_err());
        assert!(parse_duration_ms(Some(0.0)).is_err());
        assert!(parse_duration_ms(Some(-10.0)).is_err());
        assert!(parse_duration_ms(Some(f64::NAN)).is_err());
        assert!(parse_duration_ms(Some(f64::INFINITY)).is_err());
    }
}
