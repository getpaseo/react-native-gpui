use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    canvas, div, AnyElement, App, AppContext, Bounds, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent,
    Keystroke, MouseButton, ParentElement, Pixels, PlatformInput, Point, Render, Styled,
    TestAppContext, UTF16Selection, Window,
};
use rn_gpui_sys::ffi::{MountKind, MountOp, RectF};

use super::InteractiveComponent;
use crate::extensions::input::EditCommand;
use crate::mount_harness::Mouse;
use crate::store::test_support::{
    activate, apply, create, draw, focused_tag, insert, op, store_with_root,
};
use crate::store::ViewStore;

const ROOT: i32 = 1;
const STUB: i32 = 2;
const RENDERER: &str = "InteractiveStub";
const HOST: &str = "InteractiveHostStub";
const HOST_INDEX: u32 = 1900;
const EXTERNAL_HOST: &str = "InteractiveExternalHostStub";
const EXTERNAL_HOST_INDEX: u32 = 1901;

thread_local! {
    static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static CLAIMED: RefCell<Vec<Keystroke>> = const { RefCell::new(Vec::new()) };
    static HANDLES_EDITS: Cell<bool> = const { Cell::new(true) };
    static TAKES_TEXT: Cell<bool> = const { Cell::new(false) };
    static SINK: RefCell<Option<Entity<TextSink>>> = const { RefCell::new(None) };
    static EXTERNAL_VIEW: RefCell<Option<Entity<EmbeddedView>>> = const { RefCell::new(None) };
    static EXTERNAL_RECREATE: Cell<bool> = const { Cell::new(false) };
    static EXTERNAL_RENDER_COUNT: Cell<usize> = const { Cell::new(0) };
    static EXTERNAL_FOCUS_HANDLE_AT_CREATE: Cell<bool> = const { Cell::new(false) };
}

fn record(entry: String) {
    LOG.with_borrow_mut(|log| log.push(entry));
}

fn take_log() -> Vec<String> {
    LOG.with_borrow_mut(std::mem::take)
}

fn claim(keys: &[&str]) {
    CLAIMED.set(keys.iter().map(|key| parse(key)).collect());
}

/// A keystroke as a key binding spells it, so `secondary` is the platform's.
fn parse(key: &str) -> Keystroke {
    Keystroke::parse_with_os(key, crate::desktop::keymap::host_os()).unwrap()
}

fn name(keystroke: &Keystroke) -> String {
    keystroke.unparse(crate::desktop::keymap::host_os())
}

#[derive(Default)]
struct TextSink {
    marked: String,
    committed: String,
}

impl EntityInputHandler for TextSink {
    fn text_for_range(
        &mut self,
        _range: Range<usize>,
        _actual: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut gpui::Context<Self>) {}

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) {
        self.committed.push_str(text);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _selected: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) {
        self.marked = text.to_string();
    }

    fn bounds_for_range(
        &mut self,
        _range: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut gpui::Context<Self>,
    ) -> Option<usize> {
        None
    }
}

struct Stub {
    sink: Entity<TextSink>,
}

impl Stub {
    fn new(cx: &mut App) -> Rc<dyn InteractiveComponent> {
        let sink = cx.new(|_| TextSink::default());
        SINK.set(Some(sink.clone()));
        Rc::new(Self { sink })
    }
}

impl InteractiveComponent for Stub {
    fn claims_keystroke(&self, keystroke: &Keystroke, _cx: &App) -> bool {
        CLAIMED.with_borrow(|claimed| {
            claimed
                .iter()
                .any(|key| key.key == keystroke.key && key.modifiers == keystroke.modifiers)
        })
    }

    fn takes_text(&self, _cx: &App) -> bool {
        TAKES_TEXT.get()
    }

    fn on_key_down(&self, event: &KeyDownEvent, _window: &mut Window, _cx: &mut App) {
        let held = if event.is_held { " held" } else { "" };
        record(format!("down {}{held}", name(&event.keystroke)));
    }

    fn on_key_up(&self, event: &KeyUpEvent, _window: &mut Window, cx: &mut App) -> bool {
        record(format!("up {}", name(&event.keystroke)));
        self.claims_keystroke(&event.keystroke, cx)
    }

    fn on_edit_command(&self, command: EditCommand, _window: &mut Window, _cx: &mut App) -> bool {
        record(format!("edit {command:?}"));
        HANDLES_EDITS.get()
    }

    fn handle_input(
        &self,
        bounds: Bounds<Pixels>,
        focus: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.handle_input(
            focus,
            ElementInputHandler::new(bounds, self.sink.clone()),
            cx,
        );
    }
}

struct StubRenderer;

impl crate::extensions::ComponentRenderer for StubRenderer {
    fn render(
        &self,
        _node: &crate::extensions::ComponentNode,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<AnyElement> {
        None
    }

    fn interactive(
        &self,
        _node: &crate::extensions::ComponentNode,
        cx: &mut App,
    ) -> Option<Rc<dyn InteractiveComponent>> {
        Some(Stub::new(cx))
    }
}

struct StubHost;

impl crate::host_component::HostComponentSpec for StubHost {
    const NAME: &'static str = HOST;

    fn create(
        _props: crate::host_component::PropsHandle,
        _emitter: crate::host_component::EmitterHandle,
        mut cx: crate::host_component::HostContext,
    ) -> Box<dyn crate::host_component::HostObject> {
        let app = cx.app().expect("created in a mount batch");
        let component = Stub::new(app);
        cx.set_interactive(component);
        Box::new(StubHost)
    }
}

impl crate::host_component::HostObject for StubHost {
    fn update(
        &mut self,
        _props: crate::host_component::PropsHandle,
        _changed: &[u64],
        _cx: crate::host_component::HostContext,
    ) {
    }

    fn render(
        &mut self,
        _window: &mut Window,
        _cx: crate::host_component::HostContext,
    ) -> AnyElement {
        gpui::div().size_full().into_any_element()
    }

    fn render_overlay(
        &mut self,
        _window: &mut Window,
        _cx: crate::host_component::HostContext,
    ) -> Option<AnyElement> {
        None
    }

    fn command(
        &mut self,
        _index: u32,
        _args: &[crate::host_component::HostArg],
        _cx: crate::host_component::HostContext,
    ) {
    }
}

struct EmbeddedView {
    focus_handle: FocusHandle,
    sink: Entity<TextSink>,
}

impl EmbeddedView {
    fn new(cx: &mut gpui::Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let sink = cx.new(|_| TextSink::default());
        SINK.set(Some(sink.clone()));
        Self { focus_handle, sink }
    }
}

impl Render for EmbeddedView {
    fn render(&mut self, _window: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let focus_for_click = self.focus_handle.clone();
        let focus_for_input = self.focus_handle.clone();
        let sink = self.sink.clone();
        div()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                // Intentionally do not stop propagation: mirrors embedded GPUI
                // views whose mouse press bubbles to the wrapping RN node.
                window.focus(&focus_for_click, cx);
            })
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus_for_input,
                            ElementInputHandler::new(bounds, sink.clone()),
                            cx,
                        );
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

struct ExternalInteractive {
    view: Rc<RefCell<Option<Entity<EmbeddedView>>>>,
}

impl InteractiveComponent for ExternalInteractive {
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        self.view
            .borrow()
            .as_ref()
            .map(|view| view.read(cx).focus_handle.clone())
    }

    fn claims_keystroke(&self, keystroke: &Keystroke, _cx: &App) -> bool {
        CLAIMED.with_borrow(|claimed| {
            claimed
                .iter()
                .any(|key| key.key == keystroke.key && key.modifiers == keystroke.modifiers)
        })
    }

    fn takes_text(&self, _cx: &App) -> bool {
        TAKES_TEXT.get()
    }

    fn on_key_down(&self, event: &KeyDownEvent, _window: &mut Window, _cx: &mut App) {
        let held = if event.is_held { " held" } else { "" };
        record(format!("down {}{held}", name(&event.keystroke)));
    }

    fn on_key_up(&self, event: &KeyUpEvent, _window: &mut Window, cx: &mut App) -> bool {
        record(format!("up {}", name(&event.keystroke)));
        self.claims_keystroke(&event.keystroke, cx)
    }

    fn on_edit_command(&self, command: EditCommand, _window: &mut Window, _cx: &mut App) -> bool {
        record(format!("edit {command:?}"));
        HANDLES_EDITS.get()
    }

    fn handle_input(
        &self,
        _bounds: Bounds<Pixels>,
        _focus: &FocusHandle,
        _window: &mut Window,
        _cx: &mut App,
    ) {
        record("outer handle_input".to_string());
    }
}

struct ExternalStubHost {
    view: Rc<RefCell<Option<Entity<EmbeddedView>>>>,
}

impl crate::host_component::HostComponentSpec for ExternalStubHost {
    const NAME: &'static str = EXTERNAL_HOST;

    fn create(
        _props: crate::host_component::PropsHandle,
        _emitter: crate::host_component::EmitterHandle,
        mut cx: crate::host_component::HostContext,
    ) -> Box<dyn crate::host_component::HostObject> {
        let view = Rc::new(RefCell::new(None));
        let interactive = Rc::new(ExternalInteractive { view: view.clone() });
        let had_handle = cx
            .app()
            .is_some_and(|app| interactive.focus_handle(app).is_some());
        EXTERNAL_FOCUS_HANDLE_AT_CREATE.set(had_handle);
        cx.set_interactive(interactive);
        Box::new(Self { view })
    }
}

impl crate::host_component::HostObject for ExternalStubHost {
    fn update(
        &mut self,
        _props: crate::host_component::PropsHandle,
        _changed: &[u64],
        _cx: crate::host_component::HostContext,
    ) {
    }

    fn render(
        &mut self,
        _window: &mut Window,
        mut cx: crate::host_component::HostContext,
    ) -> AnyElement {
        EXTERNAL_RENDER_COUNT.set(EXTERNAL_RENDER_COUNT.get() + 1);
        let recreate = EXTERNAL_RECREATE.replace(false);
        if recreate || self.view.borrow().is_none() {
            let app = cx.app().expect("rendered with App");
            let entity = app.new(EmbeddedView::new);
            *self.view.borrow_mut() = Some(entity.clone());
            EXTERNAL_VIEW.set(Some(entity));
        }
        self.view
            .borrow()
            .as_ref()
            .expect("embedded view initialized")
            .clone()
            .into_any_element()
    }

    fn render_overlay(
        &mut self,
        _window: &mut Window,
        _cx: crate::host_component::HostContext,
    ) -> Option<AnyElement> {
        None
    }

    fn command(
        &mut self,
        _index: u32,
        _args: &[crate::host_component::HostArg],
        _cx: crate::host_component::HostContext,
    ) {
    }
}

struct Mounted {
    store: Entity<ViewStore>,
    window: gpui::AnyWindowHandle,
}

fn framed(mut node: MountOp, height: f32) -> MountOp {
    node.frame = RectF {
        x: 0.0,
        y: 0.0,
        w: 120.0,
        h: height,
    };
    node
}

fn stub_node(component: &'static str) -> MountOp {
    let mut node = create(STUB, component);
    if component == HOST {
        node.host_index = HOST_INDEX as i32;
        node.host_props_handle = crate::host_component::TEST_HANDLE;
        node.host_emitter_handle = crate::host_component::TEST_HANDLE;
    } else if component == EXTERNAL_HOST {
        node.host_index = EXTERNAL_HOST_INDEX as i32;
        node.host_props_handle = crate::host_component::TEST_HANDLE;
        node.host_emitter_handle = crate::host_component::TEST_HANDLE;
    }
    framed(node, 36.0)
}

fn root_node() -> MountOp {
    let mut root = framed(create(ROOT, "View"), 100.0);
    root.view.focusable = true;
    root.view.accessibility_responds_to_interaction = true;
    root
}

/// A focusable `View`, as `KeyboardRoot` is, around the stub, with the menu
/// accelerators and back/forward keys installed as an app installs them.
fn mount(cx: &mut TestAppContext, component: &'static str) -> Mounted {
    mount_with_initial_draw(cx, component, true)
}

fn mount_with_initial_draw(
    cx: &mut TestAppContext,
    component: &'static str,
    initial_draw: bool,
) -> Mounted {
    if component == HOST {
        crate::host_component::declare_host_component(HOST_INDEX, HOST, Default::default());
        crate::host_component::register_component(StubHost);
    } else if component == EXTERNAL_HOST {
        crate::host_component::declare_host_component(
            EXTERNAL_HOST_INDEX,
            EXTERNAL_HOST,
            Default::default(),
        );
        crate::host_component::register_component(ExternalStubHost {
            view: Rc::new(RefCell::new(None)),
        });
    } else {
        crate::extensions::register_component_renderer(RENDERER, std::sync::Arc::new(StubRenderer));
    }
    take_log();
    claim(&[]);
    HANDLES_EDITS.set(true);
    TAKES_TEXT.set(false);
    EXTERNAL_VIEW.set(None);
    EXTERNAL_RECREATE.set(false);
    EXTERNAL_RENDER_COUNT.set(0);
    EXTERNAL_FOCUS_HANDLE_AT_CREATE.set(false);

    let (store, _root) = store_with_root(cx);
    let window = store.read_with(cx, |store, _| store.window);
    activate(cx, window);
    let (host, frame_hook) = store.read_with(cx, |store, _| {
        (store.host.clone(), store.frame_hook.clone())
    });
    cx.update(|cx| {
        crate::desktop::app_menu::install(cx, "Test", false);
        // No in-window menu bar is drawn here, so the driver must not click below one.
        crate::desktop::gpui_menu::set_menu_bar_visible(
            crate::desktop::windows::MAIN_WINDOW_KEY,
            false,
        );
        crate::bootstrap::intercept_navigation_keys(cx, window.window_id(), host, frame_hook)
            .detach();
    });

    let mut stub = stub_node(component);
    stub.view.accessibility_responds_to_interaction = true;
    apply(
        cx,
        &store,
        vec![root_node(), insert(ROOT, -1), stub, insert(STUB, ROOT)],
    );
    if initial_draw {
        cx.run_until_parked();
        draw(cx, window);
    }
    Mounted { store, window }
}

impl Mounted {
    fn click_stub(&self, cx: &mut TestAppContext) {
        let mouse = Mouse::new(cx, &self.store);
        mouse.press(cx, 5.0, 5.0);
        mouse.release(cx, 5.0, 5.0);
        cx.run_until_parked();
        draw(cx, self.window);
        take_log();
        self.take_events(cx);
    }

    fn focused(&self, cx: &mut TestAppContext) -> Option<i32> {
        focused_tag(cx, &self.store, self.window)
    }

    fn press(&self, cx: &mut TestAppContext, key: &str) {
        cx.update_window(self.window, |_, window, app| {
            window.dispatch_keystroke(parse(key), app);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn send(&self, cx: &mut TestAppContext, input: PlatformInput) {
        cx.update_window(self.window, |_, window, app| {
            window.dispatch_event(input, app);
        })
        .unwrap();
        cx.run_until_parked();
    }

    /// The key events JS was sent, as `type tag`.
    fn take_events(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.store
            .read_with(cx, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, name, _)| name == "topKeyDown" || name == "topKeyUp")
            .map(|(tag, name, _)| format!("{name} {tag}"))
            .collect()
    }

    fn take_navigation(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.store
            .read_with(cx, |store, _| store.host.take_device_events())
            .into_iter()
            .filter(|name| name.starts_with("hardware"))
            .collect()
    }

    fn is_open(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.window, |_, _, _| ()).is_ok()
    }

    /// Has the component take text, and builds both nodes again, `accessible`
    /// or not.
    fn take_text(&self, cx: &mut TestAppContext, accessible: bool) {
        TAKES_TEXT.set(true);
        let updates = [root_node(), stub_node(RENDERER)].map(|mut node| {
            node.kind = MountKind::Update;
            node.view.accessibility_responds_to_interaction = true;
            node.view.accessible = accessible;
            node
        });
        apply(cx, &self.store, updates.to_vec());
        draw(cx, self.window);
        draw(cx, self.window);
    }

    fn install_shortcuts(&self, cx: &mut TestAppContext, shortcuts: serde_json::Value) {
        cx.update(|cx| {
            crate::desktop::keymap::register(cx);
            let shortcuts = crate::desktop::keymap::parse_shortcuts(&shortcuts).unwrap();
            crate::desktop::keymap::install(cx, shortcuts);
        });
        cx.run_until_parked();
        draw(cx, self.window);
    }

    fn sink(&self, cx: &mut TestAppContext) -> (String, String) {
        let sink = SINK.with_borrow(Clone::clone).expect("a stub was created");
        sink.read_with(cx, |sink, _| (sink.marked.clone(), sink.committed.clone()))
    }
}

/// Keys that a menu accelerator or back navigation would otherwise take.
fn intercepted_keys() -> Vec<&'static str> {
    let back = if cfg!(target_os = "macos") {
        "cmd-["
    } else {
        "alt-left"
    };
    vec![
        "ctrl-c",
        "ctrl-w",
        "ctrl-[",
        "secondary-w",
        "secondary-q",
        "secondary-v",
        back,
    ]
}

#[gpui::test]
fn clicking_focuses_the_node_and_an_ancestor_does_not_take_it(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);

    assert_eq!(app.focused(cx), Some(STUB));
}

#[gpui::test]
fn claimed_keys_reach_only_the_component(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    let keys = intercepted_keys();
    claim(&keys);

    for key in &keys {
        app.press(cx, key);
        let expected = format!("down {}", name(&parse(key)));
        assert_eq!(take_log(), vec![expected], "{key}");
        assert_eq!(app.take_events(cx), Vec::<String>::new(), "{key}");
        assert_eq!(app.take_navigation(cx), Vec::<String>::new(), "{key}");
        assert!(app.is_open(cx), "{key}");
    }
}

#[gpui::test]
fn the_component_is_given_the_platform_key_event(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    claim(&["ctrl-w"]);
    let keystroke = parse("ctrl-w");

    app.send(
        cx,
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: true,
            prefer_character_input: false,
        }),
    );
    app.send(cx, PlatformInput::KeyUp(KeyUpEvent { keystroke }));

    assert_eq!(take_log(), vec!["down ctrl-w held", "up ctrl-w"]);
    assert_eq!(app.take_events(cx), Vec::<String>::new());
}

#[gpui::test]
fn unclaimed_keys_behave_as_on_any_focused_node(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);

    app.press(cx, "secondary-k");

    assert_eq!(take_log(), Vec::<String>::new());
    assert_eq!(app.take_events(cx), vec![format!("topKeyDown {STUB}")]);

    let back = if cfg!(target_os = "macos") {
        "cmd-["
    } else {
        "alt-left"
    };
    app.press(cx, back);
    assert_eq!(app.take_navigation(cx), vec!["hardwareBackPress"]);

    app.press(cx, "secondary-w");
    assert!(!app.is_open(cx), "the menu accelerator closes the window");
}

#[gpui::test]
fn a_claimed_key_beats_an_app_shortcut(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    app.install_shortcuts(
        cx,
        serde_json::json!([{"id": "palette", "keys": "mod+k", "allowInTextInput": true}]),
    );

    claim(&["secondary-k"]);
    app.press(cx, "secondary-k");
    assert_eq!(take_log().len(), 1);
    assert_eq!(app.take_events(cx), Vec::<String>::new());

    claim(&[]);
    app.press(cx, "secondary-k");
    assert_eq!(take_log(), Vec::<String>::new());
    assert_eq!(
        app.take_events(cx),
        Vec::<String>::new(),
        "the shortcut takes it"
    );
}

#[gpui::test]
fn edit_commands_reach_the_component_without_a_text_selection(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);

    for (key, command) in [
        ("secondary-v", "Paste"),
        ("secondary-c", "Copy"),
        ("secondary-x", "Cut"),
        ("secondary-a", "SelectAll"),
        ("secondary-z", "Undo"),
        ("secondary-shift-z", "Redo"),
    ] {
        app.press(cx, key);
        assert_eq!(take_log(), vec![format!("edit {command}")], "{key}");
    }

    HANDLES_EDITS.set(false);
    app.take_events(cx);
    app.press(cx, "secondary-z");
    assert_eq!(take_log(), vec!["edit Undo"]);
    assert!(
        app.take_events(cx)
            .iter()
            .any(|event| event == &format!("topKeyDown {STUB}")),
        "declined Undo must fall through to topKeyDown"
    );
}

#[gpui::test]
fn an_edit_command_the_component_declines_goes_to_the_text_selection(cx: &mut TestAppContext) {
    const PARAGRAPH: i32 = 3;
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    let mut paragraph = create(PARAGRAPH, "Paragraph");
    paragraph.frame = RectF {
        x: 0.0,
        y: 40.0,
        w: 120.0,
        h: 40.0,
    };
    paragraph.has_paragraph = true;
    paragraph.paragraph.selectable = true;
    paragraph.paragraph.fragments = vec![rn_gpui_sys::ffi::TextFragmentFlat {
        text: "selected".into(),
        font_size: 16.0,
        font_weight: 400,
        ..Default::default()
    }];
    apply(cx, &app.store, vec![paragraph, insert(PARAGRAPH, ROOT)]);
    draw(cx, app.window);
    cx.update(|cx| crate::builtins::text_select::select_all(PARAGRAPH, cx));
    HANDLES_EDITS.set(false);

    app.press(cx, "secondary-c");

    assert_eq!(app.focused(cx), Some(STUB));
    assert_eq!(take_log(), vec!["edit Copy"]);
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("selected"));
}

#[gpui::test]
fn paste_without_formatting_reaches_the_component_as_paste(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    cx.update(|cx| {
        let menu = serde_json::json!([{"type": "submenu", "label": "Edit", "items": [
            {"type": "role", "role": "pasteWithoutFormatting"},
        ]}]);
        crate::desktop::app_menu::set_application_menu(cx, Some(&menu)).unwrap();
    });
    cx.run_until_parked();

    app.press(cx, "secondary-shift-v");

    assert_eq!(take_log(), vec!["edit Paste"]);
}

#[gpui::test]
fn a_component_taking_text_types_a_key_that_is_a_shortcut_elsewhere(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    app.install_shortcuts(cx, serde_json::json!([{"id": "next", "keys": "j"}]));

    app.press(cx, "j");
    assert_eq!(app.sink(cx).1, "", "the shortcut takes it");
    assert_eq!(app.take_events(cx), Vec::<String>::new());

    app.take_text(cx, false);
    app.press(cx, "j");
    assert_eq!(app.sink(cx).1, "j");
    assert_eq!(app.take_events(cx), vec![format!("topKeyDown {STUB}")]);
}

#[gpui::test]
fn a_component_taking_text_types_space_and_enter_inside_accessible_views(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    app.take_text(cx, true);
    TAKES_TEXT.set(false);

    app.press(cx, "space");
    app.press(cx, "enter");
    assert_eq!(app.sink(cx).1, "", "each is an accessibility click");

    app.take_text(cx, true);
    app.press(cx, "space");
    app.press(cx, "enter");
    assert_eq!(app.sink(cx).1, " \n");
}

#[gpui::test]
fn hiding_the_focused_node_returns_focus_to_the_app(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);
    claim(&["ctrl-c"]);

    let mut hide = stub_node(RENDERER);
    hide.kind = MountKind::Update;
    hide.view.accessibility_responds_to_interaction = true;
    hide.view.display_none = true;
    apply(cx, &app.store, vec![hide]);
    draw(cx, app.window);
    draw(cx, app.window);

    assert_eq!(app.focused(cx), Some(ROOT));
    app.press(cx, "ctrl-c");
    assert_eq!(take_log(), Vec::<String>::new());
}

#[gpui::test]
fn unmounting_the_focused_node_returns_focus_to_the_app(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);

    let mut remove = op(MountKind::Remove);
    (remove.tag, remove.parent_tag) = (STUB, ROOT);
    let mut delete = op(MountKind::Delete);
    delete.tag = STUB;
    apply(cx, &app.store, vec![remove, delete]);
    draw(cx, app.window);
    draw(cx, app.window);

    assert_eq!(app.focused(cx), Some(ROOT));
    app.press(cx, "a");
    assert_eq!(app.take_events(cx), vec![format!("topKeyDown {ROOT}")]);
}

#[gpui::test]
fn the_input_handler_receives_composed_and_typed_text(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);
    app.click_stub(cx);

    cx.update_window(app.window, |_, window, app| {
        assert!(window.simulate_marked_text("に", app));
        assert!(window.simulate_committed_text("日", app));
    })
    .unwrap();
    assert_eq!(app.sink(cx), ("に".to_string(), "日".to_string()));

    app.press(cx, "b");
    assert_eq!(app.sink(cx).1, "日b");
    assert_eq!(app.take_events(cx), vec![format!("topKeyDown {STUB}")]);
}

#[gpui::test]
fn a_host_component_can_be_interactive(cx: &mut TestAppContext) {
    let app = mount(cx, HOST);
    app.click_stub(cx);
    assert_eq!(app.focused(cx), Some(STUB));
    claim(&["ctrl-w"]);

    app.press(cx, "ctrl-w");

    assert_eq!(take_log(), vec!["down ctrl-w"]);
    assert!(app.is_open(cx));
}

#[cfg(feature = "test-driver")]
#[gpui::test]
fn the_test_driver_types_into_the_node(cx: &mut TestAppContext) {
    let app = mount(cx, RENDERER);

    TAKES_TEXT.set(true);
    for (method, params) in [
        ("type", serde_json::json!({"tag": STUB, "text": "a"})),
        (
            "ime",
            serde_json::json!({"tag": STUB, "steps": [{"mark": "に"}, {"commit": "日"}]}),
        ),
        ("press", serde_json::json!({"key": "x"})),
    ] {
        let reply = crate::test_driver::serve_request(
            serde_json::json!({"id": 1, "method": method, "params": params}),
            app.store.clone(),
            app.window,
            cx,
        );
        assert_eq!(reply["result"]["error"], serde_json::Value::Null, "{reply}");
    }

    assert_eq!(app.focused(cx), Some(STUB));
    assert_eq!(app.sink(cx), ("に".to_string(), "a日x".to_string()));
}

impl Mounted {
    fn external_focus_handle(&self, cx: &mut TestAppContext) -> Option<FocusHandle> {
        let view = EXTERNAL_VIEW.with_borrow(Clone::clone)?;
        Some(view.read_with(cx, |view, _| view.focus_handle.clone()))
    }

    fn node_focus_handle(&self, cx: &mut TestAppContext, tag: i32) -> Option<FocusHandle> {
        self.store.read_with(cx, |store, _| {
            store
                .tree
                .borrow()
                .nodes
                .get(&tag)
                .and_then(|node| node.focus_handle.clone())
        })
    }

    fn take_focus_events(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.store
            .read_with(cx, |store, _| store.host.take_dispatched_events())
            .into_iter()
            .filter(|(_, name, _)| name == "focus" || name == "blur")
            .map(|(tag, name, _)| format!("{name} {tag}"))
            .collect()
    }
}

#[gpui::test]
fn external_focus_handle_click_keeps_focus_on_embedded_view_and_identifies_node(
    cx: &mut TestAppContext,
) {
    let app = mount(cx, EXTERNAL_HOST);
    let embedded = app
        .external_focus_handle(cx)
        .expect("embedded view constructed on frame 1");

    app.click_stub(cx);

    let (window_focused, is_embedded_focused, interactive_focused, registry_tag, node_focused) = cx
        .update_window(app.window, |_, window, cx| {
            let window_focused = window.focused(cx);
            let is_embedded_focused = embedded.is_focused(window);
            let interactive_focused = super::focused(window, cx).map(|(tag, _)| tag);
            let (registry_tag, node_focused) = {
                let store = app.store.read(cx);
                let tree = store.tree.borrow();
                (
                    tree.focused_tag.get(),
                    tree.nodes.get(&STUB).is_some_and(|node| node.focused.get()),
                )
            };
            (
                window_focused,
                is_embedded_focused,
                interactive_focused,
                registry_tag,
                node_focused,
            )
        })
        .unwrap();

    assert_eq!(window_focused, Some(embedded));
    assert!(is_embedded_focused);
    assert_eq!(app.focused(cx), Some(STUB));
    assert_eq!(interactive_focused, Some(STUB));
    assert_eq!(registry_tag, Some(STUB));
    assert!(node_focused);
    assert!(
        !take_log().iter().any(|entry| entry == "outer handle_input"),
        "outer input_surface must be skipped when an external focus handle is adopted"
    );
}

#[gpui::test]
fn external_focus_handle_receives_edit_menu_commands(cx: &mut TestAppContext) {
    let app = mount(cx, EXTERNAL_HOST);
    let embedded = app
        .external_focus_handle(cx)
        .expect("embedded view constructed on frame 1");
    cx.update_window(app.window, |_, window, cx| {
        window.focus(&embedded, cx);
    })
    .unwrap();
    draw(cx, app.window);
    take_log();
    app.take_events(cx);

    for (key, command) in [
        ("secondary-z", "Undo"),
        ("secondary-shift-z", "Redo"),
        ("secondary-x", "Cut"),
        ("secondary-c", "Copy"),
        ("secondary-v", "Paste"),
        ("secondary-a", "SelectAll"),
    ] {
        app.press(cx, key);
        assert_eq!(take_log(), vec![format!("edit {command}")], "{key}");
    }

    cx.update(|cx| crate::desktop::app_menu::perform_role(cx, "copy"))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(take_log(), vec!["edit Copy"]);

    HANDLES_EDITS.set(false);
    app.take_events(cx);
    app.press(cx, "secondary-z");
    assert_eq!(take_log(), vec!["edit Undo"]);
    assert!(
        app.take_events(cx)
            .iter()
            .any(|event| event == &format!("topKeyDown {STUB}")),
        "declined Undo must fall through to topKeyDown"
    );
}

#[gpui::test]
fn external_focus_handle_unclaimed_keystrokes_bubble_to_top_key_down(cx: &mut TestAppContext) {
    let app = mount(cx, EXTERNAL_HOST);
    let embedded = app
        .external_focus_handle(cx)
        .expect("embedded view constructed on frame 1");
    cx.update_window(app.window, |_, window, cx| {
        window.focus(&embedded, cx);
    })
    .unwrap();
    draw(cx, app.window);
    take_log();
    app.take_events(cx);

    let save = parse("secondary-s");
    app.send(
        cx,
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: save.clone(),
            is_held: false,
            prefer_character_input: false,
        }),
    );
    app.send(cx, PlatformInput::KeyUp(KeyUpEvent { keystroke: save }));

    assert_eq!(
        take_log(),
        vec![format!("up {}", name(&parse("secondary-s")))]
    );
    assert_eq!(
        app.take_events(cx),
        vec![format!("topKeyDown {STUB}"), format!("topKeyUp {STUB}")]
    );

    claim(&["ctrl-w"]);
    app.press(cx, "ctrl-w");
    assert_eq!(take_log(), vec!["down ctrl-w"]);
    assert_eq!(app.take_events(cx), Vec::<String>::new());
    assert!(app.is_open(cx));

    // Embedded view still receives IME and typed text while `takes_text`
    // protects it from single-key shortcuts via outer `rn-text-input` key context.
    claim(&[]);
    TAKES_TEXT.set(true);
    let mut update = stub_node(EXTERNAL_HOST);
    update.kind = MountKind::Update;
    update.view.accessibility_responds_to_interaction = true;
    apply(cx, &app.store, vec![update]);
    draw(cx, app.window);
    app.install_shortcuts(cx, serde_json::json!([{"id": "next", "keys": "j"}]));

    cx.update_window(app.window, |_, window, app| {
        assert!(window.simulate_marked_text("に", app));
        assert!(window.simulate_committed_text("日", app));
    })
    .unwrap();
    app.press(cx, "j");
    assert_eq!(app.sink(cx), ("に".to_string(), "日j".to_string()));
    assert!(
        !take_log().iter().any(|entry| entry == "outer handle_input"),
        "outer input_surface must not run for external focus handles"
    );
}

#[gpui::test]
fn external_focus_handle_frame_1_lazy_init_adopts_without_extra_frame(cx: &mut TestAppContext) {
    let app = mount_with_initial_draw(cx, EXTERNAL_HOST, false);

    // `create` had no `&mut Window`, so `focus_handle()` was `None` before frame 1.
    // The mount batch triggers exactly one frame 1 render, which must lazily construct
    // the embedded view and adopt its FocusHandle immediately with no second frame.
    assert!(!EXTERNAL_FOCUS_HANDLE_AT_CREATE.get());
    assert_eq!(EXTERNAL_RENDER_COUNT.get(), 1);
    let first_handle = app
        .external_focus_handle(cx)
        .expect("embedded view constructed during frame 1");
    assert_eq!(app.node_focus_handle(cx, STUB), Some(first_handle.clone()));

    // Immediately after frame 1 (no extra frame needed): click, Edit menu, and topKeyDown work.
    app.click_stub(cx);
    assert_eq!(app.focused(cx), Some(STUB));
    app.press(cx, "secondary-c");
    assert_eq!(take_log(), vec!["edit Copy"]);
    app.press(cx, "secondary-s");
    assert_eq!(app.take_events(cx), vec![format!("topKeyDown {STUB}")]);

    // Replacing the embedded view swaps to the new FocusHandle and drops old FocusRegistry
    // subscriptions so focus/blur fire once without leaks or duplicate events.
    cx.update_window(app.window, |_, window, app| {
        window.blur(app);
    })
    .unwrap();
    draw(cx, app.window);
    app.take_focus_events(cx);

    EXTERNAL_RECREATE.set(true);
    let mut update = stub_node(EXTERNAL_HOST);
    update.kind = MountKind::Update;
    update.view.accessibility_responds_to_interaction = true;
    apply(cx, &app.store, vec![update]);
    draw(cx, app.window);
    let second_handle = app
        .external_focus_handle(cx)
        .expect("replacement embedded view constructed");
    assert_ne!(second_handle, first_handle);
    assert_eq!(app.node_focus_handle(cx, STUB), Some(second_handle.clone()));

    cx.update_window(app.window, |_, window, app| {
        window.focus(&second_handle, app);
    })
    .unwrap();
    draw(cx, app.window);
    assert_eq!(app.take_focus_events(cx), vec![format!("focus {STUB}")]);

    cx.update_window(app.window, |_, window, app| {
        window.focus(&first_handle, app);
    })
    .unwrap();
    draw(cx, app.window);
    let stub_focus_events: Vec<String> = app
        .take_focus_events(cx)
        .into_iter()
        .filter(|event| event.ends_with(&format!(" {STUB}")))
        .collect();
    assert_eq!(
        stub_focus_events,
        vec![format!("blur {STUB}")],
        "old FocusHandle subscriptions must be cleaned up on replacement"
    );
}

#[gpui::test]
fn external_focus_handle_hide_and_unmount_restore_focus_to_ancestor(cx: &mut TestAppContext) {
    let app = mount(cx, EXTERNAL_HOST);
    let embedded = app
        .external_focus_handle(cx)
        .expect("embedded view constructed on frame 1");
    app.click_stub(cx);
    assert_eq!(app.focused(cx), Some(STUB));
    assert_eq!(
        cx.update_window(app.window, |_, window, app| window.focused(app))
            .unwrap(),
        Some(embedded.clone())
    );

    // Hiding restores focus to ROOT.
    let mut hide = stub_node(EXTERNAL_HOST);
    hide.kind = MountKind::Update;
    hide.view.accessibility_responds_to_interaction = true;
    hide.view.display_none = true;
    apply(cx, &app.store, vec![hide]);
    draw(cx, app.window);
    draw(cx, app.window);
    assert_eq!(app.focused(cx), Some(ROOT));

    // Showing again keeps external focus adoption working on click.
    let mut show = stub_node(EXTERNAL_HOST);
    show.kind = MountKind::Update;
    show.view.accessibility_responds_to_interaction = true;
    show.view.display_none = false;
    apply(cx, &app.store, vec![show]);
    draw(cx, app.window);
    app.click_stub(cx);
    assert_eq!(app.focused(cx), Some(STUB));
    assert_eq!(
        cx.update_window(app.window, |_, window, app| window.focused(app))
            .unwrap(),
        Some(embedded)
    );

    // Unmounting restores focus to ROOT and keys reach ROOT.
    let mut remove = op(MountKind::Remove);
    (remove.tag, remove.parent_tag) = (STUB, ROOT);
    let mut delete = op(MountKind::Delete);
    delete.tag = STUB;
    apply(cx, &app.store, vec![remove, delete]);
    draw(cx, app.window);
    draw(cx, app.window);
    assert_eq!(app.focused(cx), Some(ROOT));
    app.press(cx, "a");
    assert_eq!(app.take_events(cx), vec![format!("topKeyDown {ROOT}")]);
}

#[cfg(feature = "test-driver")]
#[gpui::test]
fn external_focus_handle_works_with_test_driver(cx: &mut TestAppContext) {
    let app = mount(cx, EXTERNAL_HOST);
    TAKES_TEXT.set(true);

    for (method, params) in [
        ("focus", serde_json::json!({"tag": STUB})),
        ("type", serde_json::json!({"tag": STUB, "text": "a"})),
        (
            "ime",
            serde_json::json!({"tag": STUB, "steps": [{"mark": "に"}, {"commit": "日"}]}),
        ),
        ("press", serde_json::json!({"key": "x"})),
    ] {
        let reply = crate::test_driver::serve_request(
            serde_json::json!({"id": 1, "method": method, "params": params}),
            app.store.clone(),
            app.window,
            cx,
        );
        assert_eq!(reply["result"]["error"], serde_json::Value::Null, "{reply}");
    }

    let embedded = app
        .external_focus_handle(cx)
        .expect("embedded view initialized");
    let focused_handle = cx
        .update_window(app.window, |_, window, app| window.focused(app))
        .unwrap();
    assert_eq!(focused_handle, Some(embedded));
    assert_eq!(app.focused(cx), Some(STUB));
    assert_eq!(app.sink(cx), ("に".to_string(), "a日x".to_string()));
}
