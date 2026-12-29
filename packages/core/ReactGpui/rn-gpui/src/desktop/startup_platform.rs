//! Wraps the native `gpui::Platform` to remove duplicate startup work:
//! - Caches non-empty `displays()` results across the pre-launch display check
//!   and `App::new_app`, invalidating immediately on `on_displays_changed`.
//! - Defers `keyboard_layout()` and `keyboard_mapper()` queries until first
//!   use, and returns fresh lazy handles when `on_keyboard_layout_change` fires.

use futures::channel::oneshot;
use gpui::{
    Action, ActivationPolicy, ActivityGuard, AnyWindowHandle, AppLifecyclePhase,
    BackgroundExecutor, ClipboardItem, ClipboardReadError, CursorStyle, ForegroundExecutor,
    GraphicalEnvironment, KeybindingKeystroke, Keymap, Keystroke, Menu, MenuItem, OwnedMenu,
    PathPromptOptions, Platform, PlatformDisplay, PlatformGestures, PlatformKeyboardLayout,
    PlatformKeyboardMapper, PlatformTextSystem, PlatformWindow, PowerMode, Result,
    ScreenCaptureSource, SystemNotification, SystemNotificationResponse, Task, ThermalState,
    WindowAppearance, WindowButtonLayout, WindowParams, WindowingRequest,
};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::cell::{OnceCell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;

struct LazyKeyboardLayout {
    platform: Rc<dyn Platform>,
    inner: OnceCell<Box<dyn PlatformKeyboardLayout>>,
}

impl LazyKeyboardLayout {
    fn new(platform: Rc<dyn Platform>) -> Self {
        Self {
            platform,
            inner: OnceCell::new(),
        }
    }

    fn resolve(&self) -> &dyn PlatformKeyboardLayout {
        self.inner
            .get_or_init(|| self.platform.keyboard_layout())
            .as_ref()
    }
}

impl PlatformKeyboardLayout for LazyKeyboardLayout {
    fn id(&self) -> &str {
        self.resolve().id()
    }

    fn name(&self) -> &str {
        self.resolve().name()
    }
}

struct LazyKeyboardMapper {
    platform: Rc<dyn Platform>,
    inner: OnceCell<Rc<dyn PlatformKeyboardMapper>>,
}

impl LazyKeyboardMapper {
    fn new(platform: Rc<dyn Platform>) -> Self {
        Self {
            platform,
            inner: OnceCell::new(),
        }
    }

    fn resolve(&self) -> &dyn PlatformKeyboardMapper {
        self.inner
            .get_or_init(|| self.platform.keyboard_mapper())
            .as_ref()
    }
}

impl PlatformKeyboardMapper for LazyKeyboardMapper {
    fn map_key_equivalent(
        &self,
        keystroke: Keystroke,
        use_key_equivalents: bool,
    ) -> KeybindingKeystroke {
        // On macOS, `MacKeyboardMapper::map_key_equivalent` ignores layout
        // equivalents when `use_key_equivalents` is false (such as menu
        // accelerator bindings installed at startup). Short-circuiting here
        // avoids triggering `TISCopyCurrentKeyboardLayoutInputSource` during
        // startup while keeping Windows and Linux mapping behavior untouched.
        #[cfg(target_os = "macos")]
        if !use_key_equivalents {
            return KeybindingKeystroke::from_keystroke(keystroke);
        }
        self.resolve()
            .map_key_equivalent(keystroke, use_key_equivalents)
    }

    fn get_key_equivalents(&self) -> Option<&FxHashMap<char, char>> {
        self.resolve().get_key_equivalents()
    }
}

pub(crate) struct StartupPlatform {
    inner: Rc<dyn Platform>,
    displays_cache: Rc<RefCell<Option<Vec<Rc<dyn PlatformDisplay>>>>>,
}

impl StartupPlatform {
    pub(crate) fn new(inner: Rc<dyn Platform>) -> Rc<dyn Platform> {
        Rc::new(Self {
            inner,
            displays_cache: Rc::new(RefCell::new(None)),
        })
    }
}

impl Platform for StartupPlatform {
    fn platform_info(&self) -> gpui::PlatformInfo {
        self.inner.platform_info()
    }

    fn background_executor(&self) -> BackgroundExecutor {
        self.inner.background_executor()
    }

    fn foreground_executor(&self) -> ForegroundExecutor {
        self.inner.foreground_executor()
    }

    fn text_system(&self) -> std::sync::Arc<dyn PlatformTextSystem> {
        self.inner.text_system()
    }

    fn run(&self, on_finish_launching: Box<dyn 'static + FnOnce()>) {
        self.inner.run(on_finish_launching)
    }

    fn quit(&self) {
        self.inner.quit()
    }

    fn set_initial_windowing(&self, request: WindowingRequest) {
        self.inner.set_initial_windowing(request)
    }

    fn request_windowing(&self, request: WindowingRequest) -> Task<Result<()>> {
        self.inner.request_windowing(request)
    }

    fn restart(&self, binary_path: Option<PathBuf>, arguments: Vec<OsString>) {
        self.inner.restart(binary_path, arguments)
    }

    fn activate(&self, ignoring_other_apps: bool) {
        self.inner.activate(ignoring_other_apps)
    }

    fn set_activation_policy(&self, policy: ActivationPolicy) {
        self.inner.set_activation_policy(policy)
    }

    fn hide(&self) {
        self.inner.hide()
    }

    fn hide_other_apps(&self) {
        self.inner.hide_other_apps()
    }

    fn unhide_other_apps(&self) {
        self.inner.unhide_other_apps()
    }

    fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
        if let Some(cached) = self.displays_cache.borrow().as_ref() {
            return cached.clone();
        }
        let displays = self.inner.displays();
        if !displays.is_empty() {
            *self.displays_cache.borrow_mut() = Some(displays.clone());
        }
        displays
    }

    fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        self.inner.primary_display()
    }

    fn on_displays_changed(&self, mut callback: Box<dyn FnMut()>) {
        let cache = self.displays_cache.clone();
        self.inner.on_displays_changed(Box::new(move || {
            cache.borrow_mut().take();
            callback();
        }));
    }

    fn active_window(&self) -> Option<AnyWindowHandle> {
        self.inner.active_window()
    }

    fn window_stack(&self) -> Option<Vec<AnyWindowHandle>> {
        self.inner.window_stack()
    }

    fn is_screen_capture_supported(&self) -> bool {
        self.inner.is_screen_capture_supported()
    }

    fn screen_capture_sources(
        &self,
    ) -> oneshot::Receiver<Result<Vec<Rc<dyn ScreenCaptureSource>>>> {
        self.inner.screen_capture_sources()
    }

    fn open_window(
        &self,
        handle: AnyWindowHandle,
        options: WindowParams,
    ) -> Result<Box<dyn PlatformWindow>> {
        self.inner.open_window(handle, options)
    }

    fn window_appearance(&self) -> WindowAppearance {
        self.inner.window_appearance()
    }

    fn set_window_appearance(&self, appearance: Option<WindowAppearance>) {
        self.inner.set_window_appearance(appearance)
    }

    fn button_layout(&self) -> Option<WindowButtonLayout> {
        self.inner.button_layout()
    }

    fn open_url(&self, url: &str) {
        self.inner.open_url(url)
    }

    fn on_open_urls(&self, callback: Box<dyn FnMut(Vec<String>)>) {
        self.inner.on_open_urls(callback)
    }

    fn register_url_scheme(&self, url: &str) -> Task<Result<()>> {
        self.inner.register_url_scheme(url)
    }

    fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        self.inner.prompt_for_paths(options)
    }

    fn prompt_for_new_path(
        &self,
        directory: &Path,
        suggested_name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        self.inner.prompt_for_new_path(directory, suggested_name)
    }

    fn can_select_mixed_files_and_dirs(&self) -> bool {
        self.inner.can_select_mixed_files_and_dirs()
    }

    fn reveal_path(&self, path: &Path) {
        self.inner.reveal_path(path)
    }

    fn open_with_system(&self, path: &Path) {
        self.inner.open_with_system(path)
    }

    fn on_quit(&self, callback: Box<dyn FnMut() -> bool>) {
        self.inner.on_quit(callback)
    }

    fn on_reopen(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_reopen(callback)
    }

    fn on_system_sleep(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_system_sleep(callback)
    }

    fn on_system_wake(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_system_wake(callback)
    }

    fn on_app_lifecycle(&self, callback: Box<dyn FnMut(AppLifecyclePhase)>) {
        self.inner.on_app_lifecycle(callback)
    }

    fn on_memory_warning(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_memory_warning(callback)
    }

    fn gestures(&self) -> Option<Rc<dyn PlatformGestures>> {
        self.inner.gestures()
    }

    fn set_menus(&self, menus: Vec<Menu>, keymap: &Keymap) {
        self.inner.set_menus(menus, keymap)
    }

    fn get_menus(&self) -> Option<Vec<OwnedMenu>> {
        self.inner.get_menus()
    }

    fn set_dock_menu(&self, menu: Vec<MenuItem>, keymap: &Keymap) {
        self.inner.set_dock_menu(menu, keymap)
    }

    fn perform_dock_menu_action(&self, action: usize) {
        self.inner.perform_dock_menu_action(action)
    }

    fn add_recent_document(&self, path: &Path) {
        self.inner.add_recent_document(path)
    }

    fn update_jump_list(
        &self,
        menus: Vec<MenuItem>,
        entries: Vec<SmallVec<[PathBuf; 2]>>,
    ) -> Task<Vec<SmallVec<[PathBuf; 2]>>> {
        self.inner.update_jump_list(menus, entries)
    }

    fn on_app_menu_action(&self, callback: Box<dyn FnMut(&dyn Action)>) {
        self.inner.on_app_menu_action(callback)
    }

    fn on_will_open_app_menu(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_will_open_app_menu(callback)
    }

    fn on_validate_app_menu_command(&self, callback: Box<dyn FnMut(&dyn Action) -> bool>) {
        self.inner.on_validate_app_menu_command(callback)
    }

    fn thermal_state(&self) -> ThermalState {
        self.inner.thermal_state()
    }

    fn on_thermal_state_change(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_thermal_state_change(callback)
    }

    fn prevent_idle_sleep(&self, reason: &str) -> Task<Result<ActivityGuard>> {
        self.inner.prevent_idle_sleep(reason)
    }

    fn power_mode(&self) -> PowerMode {
        self.inner.power_mode()
    }

    fn on_power_mode_change(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_power_mode_change(callback)
    }

    fn set_app_identity(&self, identifier: &str, name: &str) {
        self.inner.set_app_identity(identifier, name)
    }

    fn show_system_notification(&self, notification: SystemNotification) {
        self.inner.show_system_notification(notification)
    }

    fn dismiss_system_notification(&self, tag: &str) {
        self.inner.dismiss_system_notification(tag)
    }

    fn on_system_notification_response(
        &self,
        callback: Box<dyn FnMut(SystemNotificationResponse)>,
    ) {
        self.inner.on_system_notification_response(callback)
    }

    fn compositor_name(&self) -> &'static str {
        self.inner.compositor_name()
    }

    fn graphical_environment(&self) -> Option<GraphicalEnvironment> {
        self.inner.graphical_environment()
    }

    fn app_path(&self) -> Result<PathBuf> {
        self.inner.app_path()
    }

    fn path_for_auxiliary_executable(&self, name: &str) -> Result<PathBuf> {
        self.inner.path_for_auxiliary_executable(name)
    }

    fn set_cursor_style(&self, style: CursorStyle) {
        self.inner.set_cursor_style(style)
    }

    fn hide_cursor_until_mouse_moves(&self) {
        self.inner.hide_cursor_until_mouse_moves()
    }

    fn is_cursor_visible(&self) -> bool {
        self.inner.is_cursor_visible()
    }

    fn should_auto_hide_scrollbars(&self) -> bool {
        self.inner.should_auto_hide_scrollbars()
    }

    fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        self.inner.read_from_clipboard()
    }

    fn write_to_clipboard(&self, item: ClipboardItem) {
        self.inner.write_to_clipboard(item)
    }

    fn read_from_clipboard_async(&self) -> Task<Result<Option<ClipboardItem>, ClipboardReadError>> {
        self.inner.read_from_clipboard_async()
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn read_from_primary(&self) -> Option<ClipboardItem> {
        self.inner.read_from_primary()
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn write_to_primary(&self, item: ClipboardItem) {
        self.inner.write_to_primary(item)
    }

    #[cfg(target_os = "macos")]
    fn read_from_find_pasteboard(&self) -> Option<ClipboardItem> {
        self.inner.read_from_find_pasteboard()
    }

    #[cfg(target_os = "macos")]
    fn write_to_find_pasteboard(&self, item: ClipboardItem) {
        self.inner.write_to_find_pasteboard(item)
    }

    fn write_credentials(&self, url: &str, username: &str, password: &[u8]) -> Task<Result<()>> {
        self.inner.write_credentials(url, username, password)
    }

    #[cfg(target_os = "macos")]
    fn write_credentials_if_not_exists(
        &self,
        url: &str,
        username: &str,
        password: &[u8],
    ) -> Task<Result<bool>> {
        self.inner
            .write_credentials_if_not_exists(url, username, password)
    }

    fn read_credentials(&self, url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
        self.inner.read_credentials(url)
    }

    fn delete_credentials(&self, url: &str) -> Task<Result<()>> {
        self.inner.delete_credentials(url)
    }

    fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
        Box::new(LazyKeyboardLayout::new(self.inner.clone()))
    }

    fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
        Rc::new(LazyKeyboardMapper::new(self.inner.clone()))
    }

    fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
        self.inner.on_keyboard_layout_change(callback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{DisplayId, TestAppContext};
    use rustc_hash::FxHashMap;
    use std::cell::{Cell, RefCell};

    struct FakeLayout {
        id: String,
        name: String,
    }

    impl PlatformKeyboardLayout for FakeLayout {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            &self.name
        }
    }

    struct FakeMapper {
        equivalents: Option<FxHashMap<char, char>>,
    }

    impl PlatformKeyboardMapper for FakeMapper {
        fn map_key_equivalent(
            &self,
            mut keystroke: Keystroke,
            use_key_equivalents: bool,
        ) -> KeybindingKeystroke {
            if use_key_equivalents {
                if let Some(map) = &self.equivalents {
                    if let Some(ch) = keystroke.key.chars().next() {
                        if keystroke.key.chars().count() == 1 {
                            if let Some(&mapped) = map.get(&ch) {
                                keystroke.key = mapped.to_string();
                            }
                        }
                    }
                }
            }
            KeybindingKeystroke::from_keystroke(keystroke)
        }

        fn get_key_equivalents(&self) -> Option<&FxHashMap<char, char>> {
            self.equivalents.as_ref()
        }
    }

    struct CountingPlatform {
        displays: RefCell<Vec<Rc<dyn PlatformDisplay>>>,
        display_calls: Cell<usize>,
        on_displays_changed_cb: RefCell<Option<Box<dyn FnMut()>>>,
        layout_id: RefCell<String>,
        layout_calls: Cell<usize>,
        mapper_calls: Cell<usize>,
        on_keyboard_layout_change_cb: RefCell<Option<Box<dyn FnMut()>>>,
    }

    impl CountingPlatform {
        fn new(displays: Vec<Rc<dyn PlatformDisplay>>, layout_id: &str) -> Rc<Self> {
            Rc::new(Self {
                displays: RefCell::new(displays),
                display_calls: Cell::new(0),
                on_displays_changed_cb: RefCell::new(None),
                layout_id: RefCell::new(layout_id.to_string()),
                layout_calls: Cell::new(0),
                mapper_calls: Cell::new(0),
                on_keyboard_layout_change_cb: RefCell::new(None),
            })
        }

        fn fire_displays_changed(&self, next: Vec<Rc<dyn PlatformDisplay>>) {
            *self.displays.borrow_mut() = next;
            let cb = self.on_displays_changed_cb.borrow_mut().take();
            if let Some(mut cb) = cb {
                cb();
                *self.on_displays_changed_cb.borrow_mut() = Some(cb);
            }
        }

        fn fire_keyboard_layout_changed(&self, next: &str) {
            *self.layout_id.borrow_mut() = next.to_string();
            let cb = self.on_keyboard_layout_change_cb.borrow_mut().take();
            if let Some(mut cb) = cb {
                cb();
                *self.on_keyboard_layout_change_cb.borrow_mut() = Some(cb);
            }
        }
    }

    impl Platform for CountingPlatform {
        fn platform_info(&self) -> gpui::PlatformInfo {
            unimplemented!()
        }
        fn background_executor(&self) -> BackgroundExecutor {
            unimplemented!()
        }
        fn foreground_executor(&self) -> ForegroundExecutor {
            unimplemented!()
        }
        fn text_system(&self) -> std::sync::Arc<dyn PlatformTextSystem> {
            unimplemented!()
        }
        fn run(&self, _on_finish_launching: Box<dyn 'static + FnOnce()>) {
            unimplemented!()
        }
        fn quit(&self) {
            unimplemented!()
        }
        fn restart(&self, _binary_path: Option<PathBuf>, _arguments: Vec<OsString>) {
            unimplemented!()
        }
        fn activate(&self, _ignoring_other_apps: bool) {
            unimplemented!()
        }
        fn hide(&self) {
            unimplemented!()
        }
        fn hide_other_apps(&self) {
            unimplemented!()
        }
        fn unhide_other_apps(&self) {
            unimplemented!()
        }
        fn displays(&self) -> Vec<Rc<dyn PlatformDisplay>> {
            self.display_calls.set(self.display_calls.get() + 1);
            self.displays.borrow().clone()
        }
        fn primary_display(&self) -> Option<Rc<dyn PlatformDisplay>> {
            self.displays().into_iter().next()
        }
        fn on_displays_changed(&self, callback: Box<dyn FnMut()>) {
            *self.on_displays_changed_cb.borrow_mut() = Some(callback);
        }
        fn active_window(&self) -> Option<AnyWindowHandle> {
            unimplemented!()
        }
        fn open_window(
            &self,
            _handle: AnyWindowHandle,
            _options: WindowParams,
        ) -> Result<Box<dyn PlatformWindow>> {
            unimplemented!()
        }
        fn window_appearance(&self) -> WindowAppearance {
            unimplemented!()
        }
        fn open_url(&self, _url: &str) {
            unimplemented!()
        }
        fn on_open_urls(&self, _callback: Box<dyn FnMut(Vec<String>)>) {
            unimplemented!()
        }
        fn register_url_scheme(&self, _url: &str) -> Task<Result<()>> {
            unimplemented!()
        }
        fn prompt_for_paths(
            &self,
            _options: PathPromptOptions,
        ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
            unimplemented!()
        }
        fn prompt_for_new_path(
            &self,
            _directory: &Path,
            _suggested_name: Option<&str>,
        ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
            unimplemented!()
        }
        fn can_select_mixed_files_and_dirs(&self) -> bool {
            unimplemented!()
        }
        fn reveal_path(&self, _path: &Path) {
            unimplemented!()
        }
        fn open_with_system(&self, _path: &Path) {
            unimplemented!()
        }
        fn on_quit(&self, _callback: Box<dyn FnMut() -> bool>) {
            unimplemented!()
        }
        fn on_reopen(&self, _callback: Box<dyn FnMut()>) {
            unimplemented!()
        }
        fn on_system_sleep(&self, _callback: Box<dyn FnMut()>) {
            unimplemented!()
        }
        fn on_system_wake(&self, _callback: Box<dyn FnMut()>) {
            unimplemented!()
        }
        fn set_menus(&self, _menus: Vec<Menu>, _keymap: &Keymap) {
            unimplemented!()
        }
        fn set_dock_menu(&self, _menu: Vec<MenuItem>, _keymap: &Keymap) {
            unimplemented!()
        }
        fn on_app_menu_action(&self, _callback: Box<dyn FnMut(&dyn Action)>) {
            unimplemented!()
        }
        fn on_will_open_app_menu(&self, _callback: Box<dyn FnMut()>) {
            unimplemented!()
        }
        fn on_validate_app_menu_command(&self, _callback: Box<dyn FnMut(&dyn Action) -> bool>) {
            unimplemented!()
        }
        fn thermal_state(&self) -> ThermalState {
            unimplemented!()
        }
        fn on_thermal_state_change(&self, _callback: Box<dyn FnMut()>) {
            unimplemented!()
        }
        fn prevent_idle_sleep(&self, _reason: &str) -> Task<Result<ActivityGuard>> {
            unimplemented!()
        }
        fn app_path(&self) -> Result<PathBuf> {
            unimplemented!()
        }
        fn path_for_auxiliary_executable(&self, _name: &str) -> Result<PathBuf> {
            unimplemented!()
        }
        fn set_cursor_style(&self, _style: CursorStyle) {
            unimplemented!()
        }
        fn hide_cursor_until_mouse_moves(&self) {
            unimplemented!()
        }
        fn is_cursor_visible(&self) -> bool {
            unimplemented!()
        }
        fn should_auto_hide_scrollbars(&self) -> bool {
            unimplemented!()
        }
        fn read_from_clipboard(&self) -> Option<ClipboardItem> {
            unimplemented!()
        }
        fn write_to_clipboard(&self, _item: ClipboardItem) {
            unimplemented!()
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        fn read_from_primary(&self) -> Option<ClipboardItem> {
            unimplemented!()
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        fn write_to_primary(&self, _item: ClipboardItem) {
            unimplemented!()
        }
        #[cfg(target_os = "macos")]
        fn read_from_find_pasteboard(&self) -> Option<ClipboardItem> {
            unimplemented!()
        }
        #[cfg(target_os = "macos")]
        fn write_to_find_pasteboard(&self, _item: ClipboardItem) {
            unimplemented!()
        }
        fn write_credentials(
            &self,
            _url: &str,
            _username: &str,
            _password: &[u8],
        ) -> Task<Result<()>> {
            unimplemented!()
        }
        fn read_credentials(&self, _url: &str) -> Task<Result<Option<(String, Vec<u8>)>>> {
            unimplemented!()
        }
        fn delete_credentials(&self, _url: &str) -> Task<Result<()>> {
            unimplemented!()
        }
        fn keyboard_layout(&self) -> Box<dyn PlatformKeyboardLayout> {
            self.layout_calls.set(self.layout_calls.get() + 1);
            let id = self.layout_id.borrow().clone();
            Box::new(FakeLayout {
                name: format!("Name({id})"),
                id,
            })
        }
        fn keyboard_mapper(&self) -> Rc<dyn PlatformKeyboardMapper> {
            self.mapper_calls.set(self.mapper_calls.get() + 1);
            let mut map = FxHashMap::default();
            if *self.layout_id.borrow() == "com.apple.keylayout.German" {
                map.insert('[', 'ö');
            }
            Rc::new(FakeMapper {
                equivalents: (!map.is_empty()).then_some(map),
            })
        }
        fn on_keyboard_layout_change(&self, callback: Box<dyn FnMut()>) {
            *self.on_keyboard_layout_change_cb.borrow_mut() = Some(callback);
        }
    }

    #[gpui::test]
    fn displays_are_deduped_across_startup_and_invalidated_on_hot_change(cx: &mut TestAppContext) {
        let initial = cx.update(|cx| cx.displays());
        assert_eq!(initial.len(), 1);
        let first_id = initial[0].id();

        cx.simulate_display_added(DisplayId::new(2), None);
        let two_displays = cx.update(|cx| cx.displays());
        assert_eq!(two_displays.len(), 2);

        let inner = CountingPlatform::new(initial, "com.apple.keylayout.US");
        let wrapped = StartupPlatform::new(inner.clone());

        let first = wrapped.displays();
        let second = wrapped.displays();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first[0].id(), first_id);
        assert_eq!(second[0].id(), first_id);
        assert_eq!(
            inner.display_calls.get(),
            1,
            "second startup displays() call should reuse cached displays"
        );

        let notified = Rc::new(Cell::new(0usize));
        let notified_clone = notified.clone();
        let wrapped_for_cb = wrapped.clone();
        wrapped.on_displays_changed(Box::new(move || {
            notified_clone.set(notified_clone.get() + 1);
            // Reading displays inside the change callback must see the fresh list.
            let refreshed = wrapped_for_cb.displays();
            assert_eq!(refreshed.len(), 2);
            assert!(refreshed.iter().any(|d| d.id() == DisplayId::new(2)));
        }));

        inner.fire_displays_changed(two_displays);
        assert_eq!(notified.get(), 1);
        assert_eq!(inner.display_calls.get(), 2);
        assert_eq!(wrapped.displays().len(), 2);
        assert_eq!(inner.display_calls.get(), 2);
    }

    #[gpui::test]
    fn empty_display_list_is_never_cached(cx: &mut TestAppContext) {
        let attached = cx.update(|cx| cx.displays());
        assert_eq!(attached.len(), 1);

        let inner = CountingPlatform::new(vec![], "com.apple.keylayout.US");
        let wrapped = StartupPlatform::new(inner.clone());

        assert!(wrapped.displays().is_empty());
        assert_eq!(inner.display_calls.get(), 1);

        // Once a display attaches (macOS wake / Linux X11 connect), the next read sees it.
        *inner.displays.borrow_mut() = attached.clone();
        let displays = wrapped.displays();
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].id(), attached[0].id());
        assert_eq!(inner.display_calls.get(), 2);
    }

    #[gpui::test]
    fn keyboard_layout_and_mapper_defer_until_read_and_refresh_on_change(cx: &mut TestAppContext) {
        let initial = cx.update(|cx| cx.displays());
        let inner = CountingPlatform::new(initial, "com.apple.keylayout.US");
        let wrapped = StartupPlatform::new(inner.clone());

        let layout = wrapped.keyboard_layout();
        let mapper = wrapped.keyboard_mapper();
        assert_eq!(
            inner.layout_calls.get(),
            0,
            "keyboard_layout() must not query OS eagerly during App::new_app"
        );
        assert_eq!(
            inner.mapper_calls.get(),
            0,
            "keyboard_mapper() must not query OS eagerly during App::new_app"
        );

        // Reading id/name initializes layout once and caches it on the handle.
        assert_eq!(layout.id(), "com.apple.keylayout.US");
        assert_eq!(layout.name(), "Name(com.apple.keylayout.US)");
        assert_eq!(inner.layout_calls.get(), 1);

        // Asking for key equivalents initializes mapper once.
        assert!(mapper.get_key_equivalents().is_none());
        assert_eq!(inner.mapper_calls.get(), 1);

        // On macOS, mapping a keystroke with `use_key_equivalents == false`
        // (such as menu accelerator bindings at startup) must not touch TIS.
        let fresh_mapper = wrapped.keyboard_mapper();
        let before_mapper_calls = inner.mapper_calls.get();
        let plain = fresh_mapper.map_key_equivalent(Keystroke::parse("cmd-k").unwrap(), false);
        assert_eq!(plain.inner().key, "k");
        if cfg!(target_os = "macos") {
            assert_eq!(inner.mapper_calls.get(), before_mapper_calls);
        } else {
            assert_eq!(inner.mapper_calls.get(), before_mapper_calls + 1);
        }

        // Runtime keyboard layout switch yields fresh layout and mapper.
        let latest_layout = Rc::new(RefCell::new(None::<Box<dyn PlatformKeyboardLayout>>));
        let latest_mapper = Rc::new(RefCell::new(None::<Rc<dyn PlatformKeyboardMapper>>));
        let ll = latest_layout.clone();
        let lm = latest_mapper.clone();
        let wrapped_cb = wrapped.clone();
        wrapped.on_keyboard_layout_change(Box::new(move || {
            *ll.borrow_mut() = Some(wrapped_cb.keyboard_layout());
            *lm.borrow_mut() = Some(wrapped_cb.keyboard_mapper());
        }));

        inner.fire_keyboard_layout_changed("com.apple.keylayout.German");
        assert_eq!(
            latest_layout.borrow().as_ref().unwrap().id(),
            "com.apple.keylayout.German"
        );
        let mapped = latest_mapper
            .borrow()
            .as_ref()
            .unwrap()
            .map_key_equivalent(Keystroke::parse("cmd-[").unwrap(), true);
        assert_eq!(mapped.inner().key, "ö");
    }
}
