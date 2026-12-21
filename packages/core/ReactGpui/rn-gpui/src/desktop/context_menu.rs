use crate::desktop::errors::DesktopError;
use crate::desktop::menu_model::{self, MenuModel, MenuNode};
use crate::desktop::windows::DesktopWindowsGlobal;
use gpui::{AnyWindowHandle, App};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;

pub struct ContextMenuRequest {
    pub window: AnyWindowHandle,
    pub x: f32,
    pub y: f32,
    pub model: MenuModel,
}

/// Settles one context menu: the module's promise, or a caller's callback.
#[derive(Clone)]
pub enum Responder {
    Desktop { reply: Rc<RefCell<Option<Reply>>> },
    Callback(Rc<RefCell<Option<Box<dyn FnMut(Option<String>)>>>>),
}

/// Answers the promise a `contextMenuShow` call is waiting on.
pub type Reply = futures::channel::oneshot::Sender<Result<serde_json::Value, DesktopError>>;

impl Responder {
    pub fn desktop(reply: Reply) -> Self {
        Self::Desktop {
            reply: Rc::new(RefCell::new(Some(reply))),
        }
    }

    pub fn callback(callback: Box<dyn FnMut(Option<String>)>) -> Self {
        Self::Callback(Rc::new(RefCell::new(Some(callback))))
    }

    pub fn resolve(&self, selection: Option<&str>) {
        match self {
            Self::Desktop { reply } => {
                if let Some(reply) = reply.borrow_mut().take() {
                    let _ = reply.send(Ok(json!({"id": selection})));
                }
            }
            Self::Callback(callback) => {
                if let Some(mut callback) = callback.borrow_mut().take() {
                    callback(selection.map(str::to_string));
                }
            }
        }
    }

    pub fn reject(&self, error: DesktopError) {
        match self {
            Self::Desktop { reply } => {
                if let Some(reply) = reply.borrow_mut().take() {
                    let _ = reply.send(Err(error));
                }
            }
            Self::Callback(callback) => {
                log::warn!("[context-menu] {error}");
                if let Some(mut callback) = callback.borrow_mut().take() {
                    callback(None);
                }
            }
        }
    }
}

pub fn target_window(cx: &mut App) -> Result<AnyWindowHandle, DesktopError> {
    cx.active_window()
        .or_else(|| {
            cx.global::<DesktopWindowsGlobal>()
                .0
                .get(crate::desktop::windows::MAIN_WINDOW_KEY)
                .map(|entry| entry.handle)
        })
        .ok_or_else(|| DesktopError::failed("no window for the context menu"))
}

pub trait ContextMenuPresenter: 'static {
    fn show(&self, cx: &mut App, request: ContextMenuRequest, responder: Responder);

    fn name(&self) -> &'static str;
}

pub struct ContextMenuPresenterGlobal(pub Rc<dyn ContextMenuPresenter>);
impl gpui::Global for ContextMenuPresenterGlobal {}

pub fn install(cx: &mut App) {
    let fake = cfg!(feature = "test-driver")
        && std::env::var("RN_GPUI_TEST_FAKE_NATIVE_UI").as_deref() == Ok("1");
    if fake {
        let fake = Rc::new(FakeContextMenu::new());
        cx.set_global(FakeContextMenuGlobal(fake.clone()));
        cx.set_global(ContextMenuPresenterGlobal(fake));
    } else if crate::desktop::gpui_menu::should_use_gpui() {
        cx.set_global(ContextMenuPresenterGlobal(Rc::new(GpuiContextMenu)));
    } else {
        cx.set_global(ContextMenuPresenterGlobal(
            Rc::new(NativeContextMenu::new()),
        ));
    }
}

/// Answers through `reply` when the menu closes.
pub fn show(
    cx: &mut App,
    items: Value,
    x: Option<f64>,
    y: Option<f64>,
    window_id: Option<u32>,
    responder: Responder,
) -> Result<(), DesktopError> {
    let model = menu_model::parse_menu(&items)?;
    let window = match window_id {
        Some(key) => cx
            .global::<DesktopWindowsGlobal>()
            .0
            .get(key)
            .map(|entry| entry.handle)
            .ok_or_else(|| DesktopError::not_found(format!("window {key} is not open")))?,
        // A hidden or off-screen window is not the platform's active window, so
        // fall back to the main window rather than failing.
        None => cx
            .active_window()
            .or_else(|| {
                cx.global::<DesktopWindowsGlobal>()
                    .0
                    .get(crate::desktop::windows::MAIN_WINDOW_KEY)
                    .map(|entry| entry.handle)
            })
            .ok_or_else(|| DesktopError::failed("no window for the context menu"))?,
    };
    let (x, y) = match (x, y) {
        (Some(x), Some(y)) => (x as f32, y as f32),
        _ => cursor_position(cx, window),
    };
    let request = ContextMenuRequest {
        window,
        x,
        y,
        model,
    };
    let presenter = cx.global::<ContextMenuPresenterGlobal>().0.clone();
    presenter.show(cx, request, responder);
    Ok(())
}

/// Presents an already-parsed model at a position in a known window.
///
/// The split exists for the native `ContextMenuView`, which parses its own props
/// before it gets here and knows which window the press arrived in. Sharing the
/// tail means the JS command and the native path cannot disagree about which
/// window hosts the menu or how the platform view is found.
///
/// A press calls this from inside the window's event dispatch, which holds the
/// window: nothing can update it until the dispatch returns, and a presenter
/// needs to (the platform view, a popup's placement). So the menu is shown one
/// turn later, once the window is free.
pub fn present(
    cx: &mut App,
    model: MenuModel,
    window: AnyWindowHandle,
    position: (f32, f32),
    responder: Responder,
) {
    cx.defer(move |cx| {
        let request = ContextMenuRequest {
            window,
            x: position.0,
            y: position.1,
            model,
        };
        let presenter = cx.global::<ContextMenuPresenterGlobal>().0.clone();
        presenter.show(cx, request, responder);
    });
}

fn cursor_position(cx: &mut App, window: AnyWindowHandle) -> (f32, f32) {
    window
        .update(cx, |_root, window, _cx| {
            let position = window.mouse_position();
            (f32::from(position.x), f32::from(position.y))
        })
        .unwrap_or((0.0, 0.0))
}

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
enum LiveNativeView {
    Ready(RetainedNativeView),
    Unsupported,
    Gone,
}

struct RetainedNativeView {
    raw: isize,
    #[cfg(target_os = "macos")]
    retained_view: cocoa::base::id,
    #[cfg(target_os = "macos")]
    retained_window: cocoa::base::id,
}

impl RetainedNativeView {
    fn as_raw(&self) -> isize {
        self.raw
    }

    #[cfg(test)]
    fn synthetic(raw: isize) -> Self {
        Self {
            raw,
            #[cfg(target_os = "macos")]
            retained_view: cocoa::base::nil,
            #[cfg(target_os = "macos")]
            retained_window: cocoa::base::nil,
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for RetainedNativeView {
    fn drop(&mut self) {
        use objc::{msg_send, sel, sel_impl};
        // SAFETY: balances the retains taken in `acquire_live_view` on the main thread.
        unsafe {
            if !self.retained_view.is_null() {
                let _: () = msg_send![self.retained_view, release];
            }
            if !self.retained_window.is_null() {
                let _: () = msg_send![self.retained_window, release];
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn acquire_live_view(window: &gpui::Window) -> LiveNativeView {
    use cocoa::base::id;
    use objc::{msg_send, sel, sel_impl};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return LiveNativeView::Unsupported;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return LiveNativeView::Unsupported;
    };
    let ns_view = appkit.ns_view.as_ptr() as id;
    if ns_view.is_null() {
        return LiveNativeView::Gone;
    }
    // SAFETY: `ns_view` comes from GPUI's live AppKit window handle on the main thread.
    // Retaining both the view and its owning `NSWindow` keeps them alive across the
    // modal menu loop even if the window closes while the menu is open.
    unsafe {
        let ns_window: id = msg_send![ns_view, window];
        if ns_window.is_null() {
            return LiveNativeView::Gone;
        }
        let _: id = msg_send![ns_view, retain];
        let _: id = msg_send![ns_window, retain];
        LiveNativeView::Ready(RetainedNativeView {
            raw: ns_view as isize,
            retained_view: ns_view,
            retained_window: ns_window,
        })
    }
}

#[cfg(target_os = "windows")]
fn acquire_live_view(window: &gpui::Window) -> LiveNativeView {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return LiveNativeView::Unsupported;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return LiveNativeView::Unsupported;
    };
    let hwnd = win32.hwnd.get();
    // SAFETY: `IsWindow` validates any HWND value on the window's thread.
    if unsafe { IsWindow(hwnd as HWND) } == 0 {
        return LiveNativeView::Gone;
    }
    LiveNativeView::Ready(RetainedNativeView { raw: hwnd })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn acquire_live_view(_window: &gpui::Window) -> LiveNativeView {
    LiveNativeView::Unsupported
}

type AcquireViewFn = dyn Fn(&gpui::Window) -> LiveNativeView;
type RunNativeShowFn = dyn Fn(isize, &ContextMenuRequest) -> Result<Option<String>, DesktopError>;

#[derive(Default)]
struct NativeMenuState {
    pending: Option<(ContextMenuRequest, Responder)>,
    scheduled: bool,
    active: bool,
}

struct ActiveGuard {
    state: Rc<RefCell<NativeMenuState>>,
}

impl ActiveGuard {
    fn enter(state: &Rc<RefCell<NativeMenuState>>) -> Self {
        state.borrow_mut().active = true;
        Self {
            state: state.clone(),
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.state.borrow_mut().active = false;
    }
}

struct NativeContextMenu {
    state: Rc<RefCell<NativeMenuState>>,
    acquire_view: Rc<AcquireViewFn>,
    run_show: Rc<RunNativeShowFn>,
}

impl NativeContextMenu {
    fn new() -> Self {
        Self {
            state: Rc::new(RefCell::new(NativeMenuState::default())),
            acquire_view: Rc::new(acquire_live_view),
            run_show: Rc::new(native_show),
        }
    }

    #[cfg(test)]
    fn with_runner(
        run_show: impl Fn(isize, &ContextMenuRequest) -> Result<Option<String>, DesktopError> + 'static,
    ) -> Self {
        Self {
            state: Rc::new(RefCell::new(NativeMenuState::default())),
            acquire_view: Rc::new(|_window| {
                LiveNativeView::Ready(RetainedNativeView::synthetic(1))
            }),
            run_show: Rc::new(run_show),
        }
    }
}

impl ContextMenuPresenter for NativeContextMenu {
    fn name(&self) -> &'static str {
        "native"
    }

    fn show(&self, cx: &mut App, request: ContextMenuRequest, responder: Responder) {
        // Native context menus run a blocking OS modal event loop (`NSMenu` /
        // `TrackPopupMenu`). `cx.defer` still runs inside `App::flush_effects`
        // while `AppCell` is mutably borrowed, so any GPUI task drained by the
        // nested runloop panics with `BorrowMutError`. Schedule onto the
        // foreground executor instead so presentation runs with no GPUI borrow.
        let (dismissed, should_spawn) = {
            let mut state = self.state.borrow_mut();
            if state.active {
                (Some(responder), false)
            } else {
                let previous = state
                    .pending
                    .replace((request, responder))
                    .map(|(_, responder)| responder);
                let should_spawn = !state.scheduled;
                if should_spawn {
                    state.scheduled = true;
                }
                (previous, should_spawn)
            }
        };
        if let Some(dismissed) = dismissed {
            dismissed.resolve(None);
        }
        if !should_spawn {
            return;
        }
        let state = self.state.clone();
        let acquire_view = self.acquire_view.clone();
        let run_show = self.run_show.clone();
        cx.spawn(async move |cx| {
            drain_native_menu(state, acquire_view, run_show, cx);
        })
        .detach();
    }
}

fn drain_native_menu(
    state: Rc<RefCell<NativeMenuState>>,
    acquire_view: Rc<AcquireViewFn>,
    run_show: Rc<RunNativeShowFn>,
    cx: &mut gpui::AsyncApp,
) {
    let dismissed_while_active = {
        let mut guard = state.borrow_mut();
        guard.scheduled = false;
        if guard.active {
            guard.pending.take().map(|(_, responder)| responder)
        } else {
            None
        }
    };
    if let Some(dismissed) = dismissed_while_active {
        dismissed.resolve(None);
        return;
    }

    let Some((request, responder)) = state.borrow_mut().pending.take() else {
        return;
    };

    // Re-validate the window and retain its platform view right before showing;
    // `update` drops both `Window` and `AppCell` borrows on return.
    let live_view = match request
        .window
        .update(cx, |_root, window, _cx| (acquire_view)(window))
    {
        Ok(view) => view,
        Err(_) => LiveNativeView::Gone,
    };

    match live_view {
        LiveNativeView::Gone => {
            responder.resolve(None);
        }
        LiveNativeView::Unsupported => {
            fallback_to_gpui_menu(cx, request, responder);
        }
        LiveNativeView::Ready(view) => {
            let result = run_modal_show(&state, view, &request, &*run_show);
            match result {
                Ok(selection) => responder.resolve(selection.as_deref()),
                Err(error) => {
                    log::error!(
                        "[context-menu] the native menu did not open, using the GPUI menu: {error}"
                    );
                    fallback_to_gpui_menu(cx, request, responder);
                }
            }
        }
    }
}

fn run_modal_show(
    state: &Rc<RefCell<NativeMenuState>>,
    view: RetainedNativeView,
    request: &ContextMenuRequest,
    run_show: &RunNativeShowFn,
) -> Result<Option<String>, DesktopError> {
    let _active = ActiveGuard::enter(state);
    run_show(view.as_raw(), request)
}

fn fallback_to_gpui_menu(
    cx: &mut gpui::AsyncApp,
    request: ContextMenuRequest,
    responder: Responder,
) {
    let window = request.window;
    let mut fallback = Some((request, responder));
    let opened = window
        .update(cx, |_root, _window, cx| {
            if let Some((request, responder)) = fallback.take() {
                GpuiContextMenu.show(cx, request, responder);
            }
        })
        .is_ok();
    if !opened {
        if let Some((_, responder)) = fallback.take() {
            responder.resolve(None);
        }
    }
}

struct GpuiContextMenu;

impl ContextMenuPresenter for GpuiContextMenu {
    fn name(&self) -> &'static str {
        "gpui"
    }

    fn show(&self, cx: &mut App, request: ContextMenuRequest, responder: Responder) {
        // Deferred: opening the menu window updates the parent window, which
        // fails while the caller still holds it.
        cx.defer(move |cx| {
            if let Err(error) = crate::desktop::gpui_menu::present(cx, request, responder.clone()) {
                responder.reject(DesktopError::failed(error));
            }
        });
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn native_show(
    native_view: isize,
    request: &ContextMenuRequest,
) -> Result<Option<String>, DesktopError> {
    use muda::ContextMenu as _;

    let menu = muda::Menu::new();
    build_muda_menu(&menu, &request.model.items)?;
    let position = muda::dpi::Position::Logical(muda::dpi::LogicalPosition::new(
        f64::from(request.x),
        f64::from(request.y),
    ));
    if native_view == 0 {
        return Err(DesktopError::failed(
            "the window has no platform view for a context menu",
        ));
    }
    // `muda` has one event channel and the app installs a handler on it (the
    // menu bar and the tray both need one), so a handler-displaced receiver
    // would never see this selection. `with_context_menu` reserves the channel
    // for the duration of the menu instead, and `show` blocks until the menu
    // closes, so the id is already in hand when it returns.
    //
    // The `bool` the popup calls return says whether an item was picked. It is
    // also `false` when the menu is dismissed, so it cannot report a menu that
    // failed to open.
    let selection = crate::desktop::menu_events::with_context_menu(|| {
        #[cfg(target_os = "macos")]
        // SAFETY: `native_view` is the live `NSView` the request was made for, and this runs on the main thread.
        unsafe {
            menu.show_context_menu_for_nsview(
                native_view as *const std::ffi::c_void,
                Some(position),
            )
        };
        #[cfg(target_os = "windows")]
        // SAFETY: `native_view` is the live `HWND` the request was made for, and this runs on the window's thread.
        unsafe {
            menu.show_context_menu_for_hwnd(native_view, Some(position))
        };
    });
    Ok(selection)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn native_show(
    _native_view: isize,
    _request: &ContextMenuRequest,
) -> Result<Option<String>, DesktopError> {
    Err(DesktopError::unsupported(
        "native context menus are not implemented on this platform yet",
    ))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
/// `Menu` and `Submenu` both append items, but the `ContextMenu` trait does not
/// cover it, so builders (context menus and the Windows menu bar) are generic
/// over this.
pub(crate) trait MudaAppend {
    fn append_all(&self, items: &[&dyn muda::IsMenuItem]) -> muda::Result<()>;
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl MudaAppend for muda::Menu {
    fn append_all(&self, items: &[&dyn muda::IsMenuItem]) -> muda::Result<()> {
        self.append_items(items)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl MudaAppend for muda::Submenu {
    fn append_all(&self, items: &[&dyn muda::IsMenuItem]) -> muda::Result<()> {
        self.append_items(items)
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn build_muda_menu(menu: &impl MudaAppend, items: &[MenuNode]) -> Result<(), DesktopError> {
    use muda::{CheckMenuItem, IconMenuItem, MenuItem, PredefinedMenuItem, Submenu};

    let mut children: Vec<Box<dyn muda::IsMenuItem>> = Vec::new();
    for node in items {
        match node {
            MenuNode::Separator => {
                children.push(Box::new(PredefinedMenuItem::separator()));
            }
            MenuNode::StandardMenu(_) => {}
            MenuNode::Item(item) => {
                if item.checked {
                    children.push(Box::new(CheckMenuItem::with_id(
                        item.id.clone(),
                        item.label.clone(),
                        item.enabled,
                        true,
                        None,
                    )));
                } else if let Some(icon) = item.icon.as_deref().and_then(muda_icon) {
                    children.push(Box::new(IconMenuItem::with_id(
                        item.id.clone(),
                        item.label.clone(),
                        item.enabled,
                        Some(icon),
                        None,
                    )));
                } else {
                    children.push(Box::new(MenuItem::with_id(
                        item.id.clone(),
                        item.label.clone(),
                        item.enabled,
                        None,
                    )));
                }
            }
            MenuNode::Submenu(submenu) => {
                let child = Submenu::new(submenu.label.clone(), submenu.enabled);
                build_muda_menu(&child, &submenu.items)?;
                children.push(Box::new(child));
            }
        }
    }
    let refs: Vec<&dyn muda::IsMenuItem> = children.iter().map(|item| item.as_ref()).collect();
    menu.append_all(&refs)
        .map_err(|error| DesktopError::failed(format!("could not build the context menu: {error}")))
}

/// A menu item's icon, if `desktop::icon` has loaded it.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn muda_icon(uri: &str) -> Option<muda::Icon> {
    let icon = crate::desktop::icon::cached(uri)?;
    muda::Icon::from_rgba(icon.rgba.clone(), icon.width, icon.height).ok()
}

pub struct FakeContextMenu {
    state: RefCell<FakeContextMenuState>,
}

#[derive(Default)]
struct FakeContextMenuState {
    model: Option<Value>,
    responder: Option<Responder>,
    position: (f32, f32),
    shown: u32,
}

pub struct FakeContextMenuGlobal(pub Rc<FakeContextMenu>);
impl gpui::Global for FakeContextMenuGlobal {}

impl FakeContextMenu {
    pub fn new() -> Self {
        Self {
            state: RefCell::new(FakeContextMenuState::default()),
        }
    }
}

impl ContextMenuPresenter for FakeContextMenu {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn show(&self, _cx: &mut App, request: ContextMenuRequest, responder: Responder) {
        let mut state = self.state.borrow_mut();
        // A second show dismisses the first with `null`.
        if let Some(previous) = state.responder.take() {
            previous.resolve(None);
        }
        state.model = Some(json!({"items": nodes_json(&request.model.items)}));
        state.position = (request.x, request.y);
        state.shown += 1;
        state.responder = Some(responder);
    }
}

pub fn nodes_json(items: &[MenuNode]) -> Vec<Value> {
    items
        .iter()
        .map(|node| match node {
            MenuNode::Separator => json!({"type": "separator"}),
            MenuNode::StandardMenu(role) => json!({"type": "role", "role": format!("{role:?}")}),
            MenuNode::Submenu(submenu) => json!({
                "type": "submenu",
                "id": submenu.id,
                "label": submenu.label,
                "enabled": submenu.enabled,
                "items": nodes_json(&submenu.items),
                "icon": submenu.icon,
            }),
            MenuNode::Item(item) => json!({
                "type": "item",
                "id": item.id,
                "label": item.label,
                "enabled": item.enabled,
                "checked": item.checked,
                "icon": item.icon,
                "iconLoaded": item
                    .icon
                    .as_deref()
                    .is_some_and(|uri| crate::desktop::icon::cached(uri).is_some()),
            }),
        })
        .collect()
}

pub fn presenter_name(cx: &App) -> &'static str {
    cx.try_global::<ContextMenuPresenterGlobal>()
        .map(|presenter| presenter.0.name())
        .unwrap_or("none")
}

pub fn fake_model(cx: &App) -> Option<Value> {
    let fake = cx.try_global::<FakeContextMenuGlobal>()?;
    let state = fake.0.state.borrow();
    Some(json!({
        "items": state.model.as_ref().and_then(|value| value.get("items")).cloned().unwrap_or(Value::Null),
        "x": state.position.0,
        "y": state.position.1,
        "shown": state.shown,
    }))
}

pub fn fake_select(cx: &App, id: &str) -> bool {
    let Some(fake) = cx.try_global::<FakeContextMenuGlobal>() else {
        return false;
    };
    let responder = fake.0.state.borrow_mut().responder.take();
    match responder {
        Some(responder) => {
            responder.resolve(Some(id));
            true
        }
        None => false,
    }
}

pub fn fake_dismiss(cx: &App) -> bool {
    let Some(fake) = cx.try_global::<FakeContextMenuGlobal>() else {
        return false;
    };
    let responder = fake.0.state.borrow_mut().responder.take();
    match responder {
        Some(responder) => {
            responder.resolve(None);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_a_malformed_model_before_presenting() {
        let error = menu_model::parse_menu(&json!([{"id": "a"}])).expect_err("label is required");
        assert_eq!(error.code, crate::desktop::errors::codes::INVALID_ARGUMENT);
    }

    struct Blank;

    impl gpui::Render for Blank {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::div()
        }
    }

    fn one_item() -> MenuModel {
        menu_model::parse_menu(&json!([{"id": "copy", "label": "Copy"}])).expect("valid")
    }

    /// Notes whether the window was free to be used when the menu was shown.
    struct Probe(Rc<RefCell<Vec<bool>>>);

    impl ContextMenuPresenter for Probe {
        fn name(&self) -> &'static str {
            "probe"
        }

        fn show(&self, cx: &mut App, request: ContextMenuRequest, _responder: Responder) {
            let free = request.window.update(cx, |_, _, _| ()).is_ok();
            self.0.borrow_mut().push(free);
        }
    }

    #[gpui::test]
    fn a_menu_asked_for_during_a_press_is_shown_once_the_window_is_free(
        cx: &mut gpui::TestAppContext,
    ) {
        let shown = Rc::new(RefCell::new(Vec::new()));
        cx.update(|app| app.set_global(ContextMenuPresenterGlobal(Rc::new(Probe(shown.clone())))));
        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        window
            .update(cx, |_, window, app| {
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (1.0, 1.0),
                    Responder::callback(Box::new(|_| {})),
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(*shown.borrow(), vec![true]);
    }

    /// A press asks for a menu while GPUI holds the window it arrived in, so
    /// the menu window is opened only once the caller has returned.
    #[gpui::test]
    fn the_gpui_menu_opens_once_the_caller_has_let_go_of_the_window(cx: &mut gpui::TestAppContext) {
        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        let open = |app: &App| {
            app.try_global::<crate::desktop::gpui_menu::PendingMenuGlobal>()
                .is_some_and(|pending| pending.0.borrow().is_some())
        };
        window
            .update(cx, |_, window, app| {
                let request = ContextMenuRequest {
                    window: window.window_handle(),
                    x: 1.0,
                    y: 1.0,
                    model: one_item(),
                };
                GpuiContextMenu.show(app, request, Responder::callback(Box::new(|_| {})));
                assert!(!open(app), "nothing opens inside the caller's update");
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|app| open(app)));
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[gpui::test]
    fn a_native_menu_that_cannot_open_falls_back_to_the_gpui_menu(cx: &mut gpui::TestAppContext) {
        cx.update(|app| {
            app.set_global(ContextMenuPresenterGlobal(
                Rc::new(NativeContextMenu::new()),
            ))
        });
        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        cx.update(|app| {
            present(
                app,
                one_item(),
                window.into(),
                (1.0, 1.0),
                Responder::callback(Box::new(|_| {})),
            );
        });
        cx.run_until_parked();
        let open = cx.update(|app| {
            app.try_global::<crate::desktop::gpui_menu::PendingMenuGlobal>()
                .is_some_and(|pending| pending.0.borrow().is_some())
        });
        assert!(open, "the GPUI menu should have taken over");
    }

    #[gpui::test]
    fn native_context_menu_allows_reentrant_app_and_window_updates_during_nested_loop(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;

        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        let window_handle: AnyWindowHandle = window.into();
        let nested_cx = cx.to_async();
        let nested_app_update_ran = Rc::new(Cell::new(false));
        let nested_window_update_ran = Rc::new(Cell::new(false));
        let spawned_task_ran = Rc::new(Cell::new(false));
        let chosen = Rc::new(RefCell::new(None::<Option<String>>));

        let presenter = Rc::new(NativeContextMenu::with_runner({
            let nested_cx = nested_cx.clone();
            let nested_app_update_ran = nested_app_update_ran.clone();
            let nested_window_update_ran = nested_window_update_ran.clone();
            move |_view, _request| {
                // Simulates a queued GPUI foreground task (e.g. ScrollIndicator::reveal)
                // firing from the OS main queue inside NSMenu / TrackPopupMenu's nested loop.
                nested_cx.update(|_app| {
                    nested_app_update_ran.set(true);
                });
                let mut nested_window_cx = nested_cx.clone();
                window_handle
                    .update(&mut nested_window_cx, |_, _, _| {
                        nested_window_update_ran.set(true);
                    })
                    .expect("window must be unborrowed during modal menu loop");
                Ok(Some("copy".to_string()))
            }
        }));
        cx.update(|app| app.set_global(ContextMenuPresenterGlobal(presenter)));

        window
            .update(cx, |_, window, app| {
                let spawned_task_ran = spawned_task_ran.clone();
                app.spawn(async move |_, cx| {
                    cx.update(|_| spawned_task_ran.set(true));
                })
                .detach();
                let chosen = chosen.clone();
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (12.0, 24.0),
                    Responder::callback(Box::new(move |selection| {
                        *chosen.borrow_mut() = Some(selection);
                    })),
                );
            })
            .unwrap();

        cx.run_until_parked();

        assert!(
            nested_app_update_ran.get(),
            "AppCell must not be borrowed during native modal menu loop"
        );
        assert!(
            nested_window_update_ran.get(),
            "Window must not be borrowed during native modal menu loop"
        );
        assert!(spawned_task_ran.get(), "queued foreground task must run");
        assert_eq!(*chosen.borrow(), Some(Some("copy".to_string())));
    }

    #[gpui::test]
    fn native_context_menu_dismisses_without_showing_if_window_closes_before_dispatch(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;

        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        let calls = Rc::new(Cell::new(0usize));
        let chosen = Rc::new(RefCell::new(None::<Option<String>>));

        let presenter = Rc::new(NativeContextMenu::with_runner({
            let calls = calls.clone();
            move |_view, _request| {
                calls.set(calls.get() + 1);
                Ok(Some("copy".to_string()))
            }
        }));
        cx.update(|app| app.set_global(ContextMenuPresenterGlobal(presenter)));

        window
            .update(cx, |_, window, app| {
                let chosen = chosen.clone();
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (12.0, 24.0),
                    Responder::callback(Box::new(move |selection| {
                        *chosen.borrow_mut() = Some(selection);
                    })),
                );
                window.remove_window();
            })
            .unwrap();

        cx.run_until_parked();

        assert_eq!(
            calls.get(),
            0,
            "native menu must not run on a closed window"
        );
        assert_eq!(*chosen.borrow(), Some(None));
    }

    #[gpui::test]
    fn native_context_menu_coalesces_pending_requests_before_showing(
        cx: &mut gpui::TestAppContext,
    ) {
        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        let shown_positions = Rc::new(RefCell::new(Vec::<(f32, f32)>::new()));
        let first_choice = Rc::new(RefCell::new(None::<Option<String>>));
        let second_choice = Rc::new(RefCell::new(None::<Option<String>>));

        let presenter = Rc::new(NativeContextMenu::with_runner({
            let shown_positions = shown_positions.clone();
            move |_view, request| {
                shown_positions.borrow_mut().push((request.x, request.y));
                Ok(Some("copy".to_string()))
            }
        }));
        cx.update(|app| app.set_global(ContextMenuPresenterGlobal(presenter)));

        window
            .update(cx, |_, window, app| {
                let first_choice = first_choice.clone();
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (10.0, 20.0),
                    Responder::callback(Box::new(move |selection| {
                        *first_choice.borrow_mut() = Some(selection);
                    })),
                );
                let second_choice = second_choice.clone();
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (30.0, 40.0),
                    Responder::callback(Box::new(move |selection| {
                        *second_choice.borrow_mut() = Some(selection);
                    })),
                );
            })
            .unwrap();

        cx.run_until_parked();

        assert_eq!(*shown_positions.borrow(), vec![(30.0, 40.0)]);
        assert_eq!(*first_choice.borrow(), Some(None));
        assert_eq!(*second_choice.borrow(), Some(Some("copy".to_string())));
    }

    #[gpui::test]
    fn native_context_menu_guards_against_overlapping_show_while_modal_is_open(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;

        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        let window_handle: AnyWindowHandle = window.into();
        let nested_cx = cx.to_async();
        let calls = Rc::new(Cell::new(0usize));
        let first_choice = Rc::new(RefCell::new(None::<Option<String>>));
        let overlapping_choice = Rc::new(RefCell::new(None::<Option<String>>));

        let presenter = Rc::new(NativeContextMenu::with_runner({
            let calls = calls.clone();
            let nested_cx = nested_cx.clone();
            let overlapping_choice = overlapping_choice.clone();
            move |_view, _request| {
                calls.set(calls.get() + 1);
                nested_cx.update(|app| {
                    let presenter = app.global::<ContextMenuPresenterGlobal>().0.clone();
                    let request = ContextMenuRequest {
                        window: window_handle,
                        x: 50.0,
                        y: 60.0,
                        model: one_item(),
                    };
                    let overlapping_choice = overlapping_choice.clone();
                    presenter.show(
                        app,
                        request,
                        Responder::callback(Box::new(move |selection| {
                            *overlapping_choice.borrow_mut() = Some(selection);
                        })),
                    );
                });
                Ok(Some("copy".to_string()))
            }
        }));
        cx.update(|app| app.set_global(ContextMenuPresenterGlobal(presenter)));

        window
            .update(cx, |_, window, app| {
                let first_choice = first_choice.clone();
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (12.0, 24.0),
                    Responder::callback(Box::new(move |selection| {
                        *first_choice.borrow_mut() = Some(selection);
                    })),
                );
            })
            .unwrap();

        cx.run_until_parked();

        assert_eq!(calls.get(), 1, "must not re-enter native modal menu");
        assert_eq!(*overlapping_choice.borrow(), Some(None));
        assert_eq!(*first_choice.borrow(), Some(Some("copy".to_string())));
    }

    #[gpui::test]
    fn native_context_menu_falls_back_to_gpui_menu_when_native_show_errors(
        cx: &mut gpui::TestAppContext,
    ) {
        let window = cx.open_window(gpui::size(gpui::px(100.0), gpui::px(100.0)), |_, _| Blank);
        let presenter = Rc::new(NativeContextMenu::with_runner(|_view, _request| {
            Err(DesktopError::failed("simulated native failure"))
        }));
        cx.update(|app| app.set_global(ContextMenuPresenterGlobal(presenter)));

        window
            .update(cx, |_, window, app| {
                present(
                    app,
                    one_item(),
                    window.window_handle(),
                    (12.0, 24.0),
                    Responder::callback(Box::new(|_| {})),
                );
            })
            .unwrap();

        cx.run_until_parked();

        let open = cx.update(|app| {
            app.try_global::<crate::desktop::gpui_menu::PendingMenuGlobal>()
                .is_some_and(|pending| pending.0.borrow().is_some())
        });
        assert!(open, "the GPUI menu should have taken over");
    }

    #[test]
    fn nodes_json_keeps_ids_and_checks() {
        let model = menu_model::parse_menu(&json!([
            {"id": "open", "label": "Open"},
            {"type": "separator"},
            {"id": "pin", "label": "Pin", "checked": true}
        ]))
        .expect("valid");
        let value = nodes_json(&model.items);
        assert_eq!(value.len(), 3);
        assert_eq!(value[2]["checked"], json!(true));
    }
}
