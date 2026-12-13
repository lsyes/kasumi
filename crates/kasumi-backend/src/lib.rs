//! winit backend with selectable `glow` or `wgpu` rendering.
//!
//! Enable exactly one of the `glow` and `wgpu` crate features. Both targets
//! share the same event handling, runtime, draw-list conversion, clipboard and
//! IME code; only window-surface creation and presentation differ.
//!
//! Each platform window owns an independent `Runtime`, GPU surface and input
//! state. The application object is shared, and `App::view` runs once per
//! window per frame. `Ui::window()` identifies the window being rendered and
//! `Ui::windows()` lists every live window. Window commands emitted from a
//! frame are executed by this backend after presentation.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use kasumi::{
    App, ClipboardAction, FrameOutput, Runtime, Theme, WindowAction, WindowInfo, WindowKey,
    WindowRequest,
};
use kasumi_core::{
    CursorIcon, DragDropEvent, GestureEvent, InputEvent, InputState, Key, Modifiers, MouseButton,
    Point, PointerKind, Size, TouchPhase, Vec2,
};
use kasumi_paint::TextEngine;
use winit::application::ApplicationHandler;
use winit::event::{
    ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, Touch as WinitTouch,
    TouchPhase as WinitTouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::window::{CursorIcon as WinitCursorIcon, Window, WindowId};

#[cfg(all(feature = "glow", feature = "wgpu"))]
compile_error!("kasumi-backend features `glow` and `wgpu` are mutually exclusive");
#[cfg(not(any(feature = "glow", feature = "wgpu")))]
compile_error!("kasumi-backend requires either the `glow` or `wgpu` feature");

#[cfg(feature = "glow")]
mod atlas;
mod atlas_shelf;
#[cfg(feature = "glow")]
mod glow_backend;
#[cfg(feature = "glow")]
pub mod renderer;
pub mod tray;
#[cfg(target_os = "linux")]
mod x11;

/// The graphics API selected for this build.
pub const RENDERER: &str = if cfg!(feature = "wgpu") {
    "wgpu"
} else {
    "glow"
};

/// Chromium normalizes a classic wheel notch to 120 logical pixels (three
/// 40 px lines). Winit reports line deltas directly, so one notch becomes one
/// Chromium wheel step in the layout's logical coordinate space.
const WHEEL_PX_PER_LINE: f32 = 120.0;

/// How long emulated mouse events are ignored after a touch sample. X11
/// forwards both representations of the same finger, and the emulated pair
/// arrives within a frame of the touch sample.
const TOUCH_MOUSE_GUARD: Duration = Duration::from_millis(150);

/// How close an emulated pointer event must be to the touch that produced it.
const EMULATED_POINTER_SLOP: f32 = 4.0;

/// Window during which pointer events that mirror a touch are dropped.
#[derive(Debug, Clone, Copy)]
struct MouseGuard {
    until: Instant,
    touched: Point,
}

impl MouseGuard {
    fn matches(self, point: Point, now: Instant) -> bool {
        now < self.until
            && (point.x - self.touched.x).abs() <= EMULATED_POINTER_SLOP
            && (point.y - self.touched.y).abs() <= EMULATED_POINTER_SLOP
    }
}

#[derive(Debug, Clone)]
pub struct WindowOptions {
    pub title: String,
    pub logical_size: Size,
    pub min_size: Option<Size>,
    pub theme: Theme,
    pub vsync: bool,
    /// Window decorations. Overlay surfaces and input-method popups turn this
    /// off.
    pub decorations: bool,
    pub resizable: bool,
    /// An ARGB surface. The compositor must support alpha; the renderer clears
    /// with the alpha of the theme background.
    pub transparent: bool,
    pub always_on_top: bool,
    /// Whether the window accepts focus when it appears. Candidate popups use
    /// `false` so the application keeps keyboard focus.
    pub focusable: bool,
    /// X11 override-redirect. winit ignores this on Wayland, where the native
    /// layer-shell backend is used instead.
    pub override_redirect: bool,
    /// Initial outer position in logical coordinates. Wayland compositors do
    /// not let clients position normal windows; X11 and XWayland do.
    pub position: Option<Point>,
    /// X11 `WM_CLASS` as `(general, instance)`.
    pub x11_class: Option<(String, String)>,
    /// X11 input shape in window coordinates. Pixels outside these rectangles
    /// are click-through even though the window is physically larger. This is
    /// how the transparent margins around a candidate card stay usable.
    pub input_region: Option<Vec<kasumi_core::Rect>>,
    /// Force winit's X11 backend even when a Wayland display is available.
    /// Useful for XWayland overlays and for testing the X11 path.
    pub force_x11: bool,
    /// Registers a system tray with this menu. `None` leaves the app without
    /// one, which is what a library test or a headless run wants.
    ///
    /// The menu is a snapshot: the backend posts [`tray::TrayEvent`]s to the
    /// application, which updates the menu with
    /// [`TrayHandle::set_menu`](tray::TrayHandle::set_menu).
    pub tray: Option<tray::TrayMenu>,
}

impl Default for WindowOptions {
    fn default() -> Self {
        Self {
            title: "Kasumi".to_owned(),
            logical_size: Size::new(1100.0, 760.0),
            min_size: Some(Size::new(640.0, 480.0)),
            theme: Theme::default(),
            vsync: true,
            decorations: true,
            resizable: true,
            transparent: false,
            always_on_top: false,
            focusable: true,
            override_redirect: false,
            position: None,
            x11_class: None,
            input_region: None,
            force_x11: false,
            tray: None,
        }
    }
}

impl WindowOptions {
    pub fn from_request(request: WindowRequest, fallback_theme: Theme) -> Self {
        Self {
            title: request.title,
            logical_size: request.size,
            min_size: request.min_size,
            theme: request.theme.unwrap_or(fallback_theme),
            vsync: request.vsync,
            ..Self::default()
        }
    }
}

impl WindowOptions {
    /// A frameless, transparent, always-on-top popup suitable for an IME
    /// candidate window. On X11 it also becomes override-redirect so the
    /// window manager never focuses it.
    pub fn overlay(size: Size) -> Self {
        Self {
            title: "Kasumi Overlay".to_owned(),
            logical_size: size,
            min_size: None,
            decorations: false,
            resizable: false,
            transparent: true,
            always_on_top: true,
            focusable: false,
            override_redirect: true,
            x11_class: Some(("kasumi-overlay".to_owned(), "Kasumi-overlay".to_owned())),
            ..Self::default()
        }
    }

    pub fn with_position(mut self, position: Point) -> Self {
        self.position = Some(position);
        self
    }

    pub fn with_transparent(mut self, transparent: bool) -> Self {
        self.transparent = transparent;
        self
    }

    pub fn with_always_on_top(mut self, always_on_top: bool) -> Self {
        self.always_on_top = always_on_top;
        self
    }

    pub fn with_decorations(mut self, decorations: bool) -> Self {
        self.decorations = decorations;
        self
    }

    pub fn with_focusable(mut self, focusable: bool) -> Self {
        self.focusable = focusable;
        self
    }

    pub fn with_force_x11(mut self, force_x11: bool) -> Self {
        self.force_x11 = force_x11;
        self
    }
}

struct GpuState {
    backend: GpuBackend,
    physical_size: (u32, u32),
}

impl GpuState {
    fn new(event_loop: &ActiveEventLoop, options: &WindowOptions) -> Result<Self> {
        let backend = GpuBackend::new(event_loop, options)?;
        let initial = backend.window().inner_size();
        let physical_size = (initial.width, initial.height);
        Ok(Self {
            backend,
            physical_size,
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.backend.resize(width, height);
            self.physical_size = (width, height);
        }
    }

    fn scale_factor(&self) -> f32 {
        self.backend.window().scale_factor() as f32
    }

    fn logical_size(&self) -> Size {
        let scale = self.scale_factor().max(0.01);
        Size::new(
            self.physical_size.0 as f32 / scale,
            self.physical_size.1 as f32 / scale,
        )
    }

    fn window(&self) -> &Window {
        self.backend.window()
    }

    fn render(&mut self, runtime: &Runtime, clear: kasumi_core::Color) -> Result<()> {
        let result = self
            .backend
            .render(runtime, self.logical_size(), self.physical_size, clear);
        self.backend.poll();
        result
    }
}

#[cfg(feature = "glow")]
type GpuBackend = glow_backend::GlowBackend;
#[cfg(feature = "wgpu")]
type GpuBackend = wgpu_renderer::WgpuBackend;

#[cfg(feature = "wgpu")]
mod wgpu_renderer;

struct WindowState {
    key: WindowKey,
    title: String,
    is_primary: bool,
    focused: bool,
    gpu: GpuState,
    runtime: Runtime,
    pending_events: Vec<InputEvent>,
    pointer: Point,
    pointer_inside: bool,
    /// Which device last moved the pointer. A touch sample never hovers.
    pointer_kind: PointerKind,
    /// Deadline and position of a touch that may be followed by emulated mouse
    /// events.
    ///
    /// X11 delivers a touch as both XInput2 touch samples and the server's
    /// emulated pointer events. Without a guard a single tap would press,
    /// release and click twice. Both the time and the position must match, so a
    /// real mouse action right after a tap elsewhere still works.
    mouse_guard: Option<MouseGuard>,
    /// Whether the hardware cursor is hidden because a finger last drove the
    /// pointer.
    cursor_hidden: bool,
    modifiers: Modifiers,
    cursor: CursorIcon,
    next_frame_at: Option<Instant>,
    occluded: bool,
    accepts_ime: bool,
    /// Files reported by the platform drag session that has not ended yet.
    drag_paths: Vec<std::path::PathBuf>,
}

impl WindowState {
    fn info(&self) -> WindowInfo {
        WindowInfo {
            key: self.key,
            title: self.title.clone(),
            size: self.gpu.logical_size(),
            scale_factor: self.gpu.scale_factor(),
            is_primary: self.is_primary,
            focused: self.focused,
        }
    }

    fn request_redraw(&self) {
        self.gpu.window().request_redraw();
    }

    fn hover_would_change(&self, point: Point, inside: bool) -> bool {
        let next = if inside {
            self.runtime.hover_at(point)
        } else {
            None
        };
        next != self.runtime.hovered()
    }

    fn push(&mut self, event: InputEvent) {
        self.pending_events.push(event);
    }

    /// True when `point` looks like the emulated pointer of a recent touch
    /// rather than an independent mouse action.
    fn mouse_guarded_at(&self, point: Point) -> bool {
        self.mouse_guard
            .is_some_and(|guard| guard.matches(point, Instant::now()))
    }

    /// Hides the pointer glyph while a finger drives the UI and restores it as
    /// soon as a real mouse moves again.
    fn show_cursor(&mut self, hidden: bool) {
        if self.cursor_hidden != hidden {
            self.cursor_hidden = hidden;
            self.gpu.window().set_cursor_visible(hidden);
        }
    }
}

struct BackendApp<A: App> {
    app: A,
    options: WindowOptions,
    texts: Arc<TextEngine>,
    windows: HashMap<WindowId, WindowState>,
    next_window_key: u64,
    clipboard: Option<arboard::Clipboard>,
    error: Option<anyhow::Error>,
    stats: bool,
    exit_after_frames: Option<u64>,
    rendered_frames: u64,
    /// Wakes the winit loop from resource worker threads.
    proxy: EventLoopProxy<()>,
    start: Instant,
    /// The platform tray, when one was requested.
    tray: Option<tray::platform::Tray>,
    /// Tray activations waiting for the application to collect them.
    tray_events: Vec<tray::TrayEvent>,
}

impl<A: App> BackendApp<A> {
    fn new(
        app: A,
        options: WindowOptions,
        texts: Arc<TextEngine>,
        proxy: EventLoopProxy<()>,
    ) -> Self {
        let exit_after_frames = std::env::var("KASUMI_EXIT_AFTER_FRAMES")
            .ok()
            .and_then(|value| value.parse().ok());
        let stats = std::env::var_os("KASUMI_STATS").is_some();
        Self {
            app,
            options,
            texts,
            windows: HashMap::new(),
            next_window_key: 2,
            clipboard: None,
            error: None,
            stats,
            exit_after_frames,
            rendered_frames: 0,
            proxy,
            start: Instant::now(),
            tray: None,
            tray_events: Vec::new(),
        }
    }

    /// Registers the system tray and keeps it for the lifetime of the loop.
    fn install_tray(&mut self, menu: tray::TrayMenu, wake: Option<tray::WakeCallback>) {
        self.tray = Some(tray::platform::Tray::new(menu, wake));
    }

    /// Applies pending tray activations and rebuilds the menu when an item with
    /// a check mark changed.
    fn drain_tray(&mut self) {
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        let events = tray.poll();
        if events.is_empty() {
            return;
        }
        let mut rebuild = false;
        for event in events {
            match &event {
                tray::TrayEvent::Activated { .. } => rebuild = true,
                tray::TrayEvent::Unavailable { reason } => {
                    eprintln!("kasumi: the system tray is unavailable: {reason}");
                }
            }
            self.tray_events.push(event);
        }
        if rebuild {
            // The menu may carry check marks the activation flipped; hand the
            // current snapshot back so the desktop shows the new state.
            let snapshot = tray.snapshot();
            tray.set_menu(snapshot.menu);
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        self.error = Some(error);
        event_loop.exit();
    }

    fn allocate_key(&mut self, primary: bool) -> WindowKey {
        if primary {
            return WindowKey::MAIN;
        }
        let key = WindowKey(self.next_window_key);
        self.next_window_key = self.next_window_key.saturating_add(1);
        key
    }

    /// Creates a platform window, GPU surface and runtime. The window is not
    /// given its first frame here; it is requested from the event loop.
    fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        options: WindowOptions,
        primary: bool,
    ) -> Result<WindowId> {
        let gpu = GpuState::new(event_loop, &options)?;
        #[cfg(target_os = "linux")]
        if let Some(region) = options.input_region.as_ref()
            && let Err(error) = x11::set_input_region(gpu.window(), region)
        {
            eprintln!("kasumi: failed to set the X11 input region: {error}");
        }
        let window_id = gpu.window().id();
        let key = self.allocate_key(primary);
        let viewport = gpu.logical_size();
        let info = WindowInfo {
            key,
            title: options.title.clone(),
            size: viewport,
            scale_factor: gpu.scale_factor(),
            is_primary: primary,
            focused: true,
        };
        let mut runtime = Runtime::new(Arc::clone(&self.texts), viewport, options.theme.clone());
        runtime.set_window_info(info.clone());
        let proxy = self.proxy.clone();
        runtime.set_resource_wake_callback(Arc::new(move || {
            let _ = proxy.send_event(());
        }));
        let mut infos: Vec<WindowInfo> = self
            .windows
            .values()
            .map(WindowState::info)
            .chain(std::iter::once(info))
            .collect();
        infos.sort_by_key(|info| info.key);
        runtime.set_windows(infos);
        let state = WindowState {
            key,
            title: options.title,
            is_primary: primary,
            focused: true,
            gpu,
            runtime,
            pending_events: Vec::new(),
            pointer: Point::ZERO,
            pointer_inside: true,
            pointer_kind: PointerKind::Mouse,
            mouse_guard: None,
            cursor_hidden: false,
            modifiers: Modifiers::default(),
            cursor: CursorIcon::Default,
            next_frame_at: None,
            occluded: false,
            accepts_ime: false,
            drag_paths: Vec::new(),
        };
        state.request_redraw();
        self.windows.insert(window_id, state);
        Ok(window_id)
    }

    fn request_all_redraw(&self) {
        for state in self.windows.values() {
            state.request_redraw();
        }
    }

    fn window_id_for_key(&self, key: WindowKey) -> Option<WindowId> {
        self.windows
            .iter()
            .find_map(|(id, state)| (state.key == key).then_some(*id))
    }

    /// Create clipboard access on first use, after the window and event loop
    /// exist. Failed initialization is retried on the next request.
    fn clipboard(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.clipboard.is_none() {
            match arboard::Clipboard::new() {
                Ok(clipboard) => self.clipboard = Some(clipboard),
                Err(error) => {
                    eprintln!("kasumi: failed to initialize the clipboard: {error}");
                    return None;
                }
            }
        }
        self.clipboard.as_mut()
    }

    fn read_clipboard(&mut self) -> Option<String> {
        match self.clipboard().map(arboard::Clipboard::get_text) {
            Some(Ok(text)) if !text.is_empty() => Some(text),
            Some(Ok(_)) => {
                eprintln!("kasumi: clipboard contains no text");
                None
            }
            Some(Err(error)) => {
                eprintln!("kasumi: failed to read the clipboard: {error}");
                None
            }
            None => None,
        }
    }

    /// Run one frame for `state` and present it. Returns false when the window
    /// was closed by a window command during this frame.
    fn render_window(&mut self, event_loop: &ActiveEventLoop, state: &mut WindowState) -> bool {
        if state.occluded {
            return true;
        }
        if state.gpu.physical_size.0 == 0 || state.gpu.physical_size.1 == 0 {
            return true;
        }
        let scale = state.gpu.scale_factor().max(0.01);
        let viewport = state.gpu.logical_size();

        let info = WindowInfo {
            size: viewport,
            scale_factor: scale,
            focused: state.focused,
            ..state.info()
        };
        state.runtime.set_window_info(info.clone());
        let mut infos: Vec<WindowInfo> = self
            .windows
            .values()
            .filter(|other| other.key != state.key)
            .map(WindowState::info)
            .chain(std::iter::once(info))
            .collect();
        infos.sort_by_key(|info| info.key);
        state.runtime.set_windows(infos);

        let input = InputState {
            time: self.start.elapsed().as_secs_f64(),
            viewport,
            scale_factor: scale,
            pointer: state.pointer,
            pointer_inside: state.pointer_inside,
            pointer_kind: state.pointer_kind,
            modifiers: state.modifiers,
            events: std::mem::take(&mut state.pending_events),
        };

        let tray_status = self
            .tray
            .as_ref()
            .map(tray::platform::Tray::status)
            .unwrap_or(tray::TrayStatus::Disabled);
        let tray_events = std::mem::take(&mut self.tray_events);
        state.runtime.set_tray_state(tray_status, tray_events);

        let output = state.runtime.frame(&mut self.app, input);
        if let Some(menu) = state.runtime.take_tray_menu()
            && let Some(tray) = self.tray.as_mut()
        {
            tray.set_menu(menu);
        }
        let FrameOutput {
            cursor,
            next_frame_in,
            clipboard,
            ime,
            window_actions,
            stats,
        } = output;

        if ime.focused != state.accepts_ime {
            state.accepts_ime = ime.focused;
            state.gpu.window().set_ime_allowed(ime.focused);
            if !ime.focused {
                state.runtime.take_ime_area_update(kasumi_core::Rect::ZERO);
            }
        }
        if ime.focused
            && let Some(rect) = ime.cursor
            && let Some(rect) = state.runtime.take_ime_area_update(rect)
        {
            state.gpu.window().set_ime_cursor_area(
                winit::dpi::LogicalPosition::new(rect.left(), rect.top()),
                winit::dpi::LogicalSize::new(rect.width().max(2.0), rect.height().max(1.0)),
            );
        }
        let target = state.runtime.frame_clipboard_target();
        let read_requested = clipboard.as_ref() == Some(&ClipboardAction::ReadText);
        let paste_text = if read_requested {
            self.read_clipboard()
        } else {
            None
        };

        let clear = if self.options.transparent {
            kasumi_core::Color::TRANSPARENT
        } else {
            state.runtime.theme().colors.background
        };
        if let Err(error) = state.gpu.render(&state.runtime, clear) {
            self.fail(event_loop, error);
            return true;
        }

        // A finger never shows a mouse cursor: there is no pointer glyph on a
        // touch screen, and winit would otherwise leave a resize or text cursor
        // stuck where the finger last touched.
        let cursor = if state.cursor_hidden {
            CursorIcon::Default
        } else {
            cursor
        };
        if cursor != state.cursor {
            state.cursor = cursor;
            state.gpu.window().set_cursor(winit_cursor(cursor));
        }
        if let Some(text) = paste_text {
            state.pending_events.push(match target {
                Some(target) => InputEvent::PasteTo { target, text },
                None => InputEvent::Paste(text),
            });
        }

        // The loop below must not keep the old frame alive; borrow only the
        // state needed for scheduling after the render.
        match next_frame_in {
            Some(delay) if delay.is_zero() => {
                state.gpu.window().request_redraw();
                state.next_frame_at = None;
            }
            Some(delay) => {
                state.next_frame_at = Some(Instant::now() + delay);
            }
            None => {
                state.next_frame_at = None;
            }
        }

        self.rendered_frames += 1;
        if self.stats && (stats.frame <= 3 || stats.frame % 120 == 0) {
            eprintln!(
                "kasumi: {} · frame {} · {} nodes · {} resources · layout updates {}/{} \
                 measures {} · {} rects {} glyphs {} images · {:.2} ms",
                state.key,
                stats.frame,
                stats.nodes,
                stats.resources,
                stats.layout.style_updates,
                stats.layout.child_updates,
                stats.layout.measures,
                stats.paint.rects,
                stats.paint.glyphs,
                stats.paint.images,
                stats.cpu_time.as_secs_f64() * 1000.0
            );
        }

        let keep = self.apply_window_actions(event_loop, state, window_actions);

        if let Some(limit) = self.exit_after_frames
            && self.rendered_frames >= limit
        {
            event_loop.exit();
        }

        if let Some(ClipboardAction::SetText(text)) = clipboard.as_ref()
            && let Some(clipboard) = self.clipboard()
            && let Err(error) = clipboard.set_text(text.clone())
        {
            eprintln!("kasumi: failed to update the clipboard: {error}");
        }

        keep
    }

    /// Executes window commands requested during a frame.
    ///
    /// Returns false when the currently rendered window closed itself and must
    /// not be reinserted into the map.
    fn apply_window_actions(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: &mut WindowState,
        actions: Vec<WindowAction>,
    ) -> bool {
        let mut keep = true;
        for action in actions {
            match action {
                WindowAction::Open(request) => {
                    let options = WindowOptions::from_request(request, self.options.theme.clone());
                    match self.create_window(event_loop, options, false) {
                        Ok(_) => self.request_all_redraw(),
                        Err(error) => {
                            eprintln!("kasumi: failed to open a window: {error}");
                            self.error = Some(error);
                        }
                    }
                    state.request_redraw();
                }
                WindowAction::Close(key) => {
                    if key == state.key {
                        keep = false;
                    } else if let Some(window_id) = self.window_id_for_key(key) {
                        self.windows.remove(&window_id);
                    }
                    if keep {
                        state.request_redraw();
                    }
                    self.request_all_redraw();
                    if !keep && self.windows.is_empty() {
                        event_loop.exit();
                    }
                }
                WindowAction::Focus(key) => {
                    if key == state.key {
                        state.gpu.window().focus_window();
                    } else if let Some(window_id) = self.window_id_for_key(key)
                        && let Some(target) = self.windows.get(&window_id)
                    {
                        target.gpu.window().focus_window();
                    }
                }
                WindowAction::SetTitle { window, title } => {
                    if window == state.key {
                        state.title = title.clone();
                        state.gpu.window().set_title(&title);
                    } else if let Some(window_id) = self.window_id_for_key(window)
                        && let Some(target) = self.windows.get_mut(&window_id)
                    {
                        target.title = title.clone();
                        target.gpu.window().set_title(&title);
                    }
                    state.request_redraw();
                    self.request_all_redraw();
                }
                WindowAction::SetPosition { window, position } => {
                    let win = if window == state.key {
                        Some(state.gpu.window())
                    } else {
                        self.window_id_for_key(window)
                            .and_then(|id| self.windows.get(&id))
                            .map(|target| target.gpu.window())
                    };
                    if let Some(win) = win {
                        win.set_outer_position(winit::dpi::LogicalPosition::new(
                            position.x, position.y,
                        ));
                    }
                }
            }
        }
        keep
    }

    fn dispatch_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        state: &mut WindowState,
        event: WindowEvent,
    ) -> bool {
        match event {
            WindowEvent::CloseRequested => return false,
            WindowEvent::Resized(size) => {
                state.gpu.resize(size.width, size.height);
                state.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                state.request_redraw();
            }
            WindowEvent::Occluded(occluded) => {
                state.occluded = occluded;
                if !occluded {
                    state.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale = state.gpu.scale_factor();
                if state.mouse_guarded_at(Point::new(
                    position.x as f32 / scale,
                    position.y as f32 / scale,
                )) {
                    return true;
                }
                state.show_cursor(false);
                let point = Point::new(position.x as f32 / scale, position.y as f32 / scale);
                state.pointer = point;
                state.pointer_inside = true;
                state.pointer_kind = PointerKind::Mouse;
                // While files hover over the window the platform owns the drag
                // session; report the pointer so a drop indicator can follow it.
                if !state.drag_paths.is_empty() {
                    state.push(InputEvent::DragDrop(DragDropEvent::Over {
                        paths: state.drag_paths.clone(),
                        position: point,
                    }));
                    state.request_redraw();
                }
                // A pointer move that stays inside the same hover target
                // changes nothing on screen. Skipping the frame here keeps
                // idle UI genuinely idle even when the compositor delivers a
                // steady trickle of motion events.
                if state.hover_would_change(point, true) || state.runtime.pointer_captured() {
                    state.push(InputEvent::PointerMoved(point));
                    state.request_redraw();
                }
            }
            WindowEvent::CursorEntered { .. } => {
                state.pointer_inside = true;
                state.pointer_kind = PointerKind::Mouse;
                state.show_cursor(false);
                if state.hover_would_change(state.pointer, true) {
                    state.push(InputEvent::PointerMoved(state.pointer));
                    state.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                let had_hover = state.runtime.hovered().is_some();
                state.pointer_inside = false;
                if had_hover {
                    state.push(InputEvent::PointerLeft);
                    state.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: input_state,
                button,
                ..
            } => {
                if state.mouse_guarded_at(state.pointer) {
                    return true;
                }
                // A real button press means a hover-capable device is in use
                // again, even when the cursor has not moved since the last tap.
                state.pointer_kind = PointerKind::Mouse;
                state.show_cursor(false);
                let button = mouse_button(button);
                let event = match input_state {
                    ElementState::Pressed => InputEvent::PointerDown {
                        position: state.pointer,
                        button,
                    },
                    ElementState::Released => InputEvent::PointerUp {
                        position: state.pointer,
                        button,
                    },
                };
                state.push(event);
                state.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // A wheel or touchpad scroll means a hover-capable device is in
                // use again, so hover reporting resumes for the next motion.
                state.pointer_kind = PointerKind::Mouse;
                state.show_cursor(false);
                let scale = state.gpu.scale_factor();
                let (delta, line_delta) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (
                        Vec2::new(x * WHEEL_PX_PER_LINE, -y * WHEEL_PX_PER_LINE),
                        Some(Vec2::new(x, -y)),
                    ),
                    MouseScrollDelta::PixelDelta(position) => (
                        Vec2::new(position.x as f32 / scale, -position.y as f32 / scale),
                        None,
                    ),
                };
                let delta = if state.modifiers.shift && delta.x.abs() < 0.01 {
                    Vec2::new(delta.y, 0.0)
                } else {
                    delta
                };
                state.push(InputEvent::ScrollAt {
                    delta,
                    line_delta,
                    time: self.start.elapsed().as_secs_f64(),
                });
                state.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                state.modifiers = modifiers_from_winit(modifiers.state());
                state.push(InputEvent::ModifiersChanged(state.modifiers));
                state.request_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let key = map_key(&event.logical_key);
                match event.state {
                    ElementState::Pressed => {
                        if let Some(key) = key.clone() {
                            state.push(InputEvent::KeyDown {
                                key,
                                repeat: event.repeat,
                            });
                        }
                        if (state.modifiers.ctrl || state.modifiers.logo)
                            && matches!(
                                &event.logical_key,
                                WinitKey::Character(text) if text.eq_ignore_ascii_case("v")
                            )
                        {
                            let has_focused_text = state.runtime.text_input_focused();
                            if !has_focused_text {
                                state.request_redraw();
                                return true;
                            }
                            if let Some(text) = self.read_clipboard() {
                                state.push(InputEvent::Paste(text));
                            }
                            state.request_redraw();
                            return true;
                        }
                        // Shortcut chords (Ctrl/Command + letter) are handled
                        // by the runtime from KeyDown. winit still reports the
                        // letter as `event.text`, and inserting it would
                        // silently replace the selection the shortcut just
                        // made (e.g. Ctrl+A followed by "a").
                        let shortcut =
                            state.modifiers.ctrl || state.modifiers.logo || state.modifiers.alt;
                        if let Some(text) = event.text.as_ref()
                            && !shortcut
                            && !text.chars().all(char::is_control)
                        {
                            state.push(InputEvent::Text(text.to_string()));
                        }
                    }
                    ElementState::Released => {
                        if let Some(key) = key {
                            state.push(InputEvent::KeyUp { key });
                        }
                    }
                }
                state.request_redraw();
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                state.push(InputEvent::Text(text));
                state.request_redraw();
            }
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
                state.push(InputEvent::ImePreedit { text, cursor });
                state.request_redraw();
            }
            WindowEvent::Touch(touch) => {
                if handle_touch(state, touch) {
                    state.request_redraw();
                }
            }
            WindowEvent::PinchGesture { delta, phase, .. } => {
                let center = state.pointer;
                if let Some(gesture) = pinch_gesture(center, delta, phase) {
                    state.push(InputEvent::Gesture(gesture));
                    state.request_redraw();
                }
            }
            WindowEvent::RotationGesture { delta, .. } => {
                let radians = (delta as f64).to_radians() as f32;
                if radians.abs() > 0.0 {
                    state.push(InputEvent::Gesture(GestureEvent::Rotate {
                        center: state.pointer,
                        delta: radians,
                    }));
                    state.request_redraw();
                }
            }
            WindowEvent::DoubleTapGesture { .. } => {
                state.push(InputEvent::Gesture(GestureEvent::Tap {
                    position: state.pointer,
                    count: 2,
                }));
                state.request_redraw();
            }
            WindowEvent::PanGesture { delta, .. } => {
                state.push(InputEvent::Gesture(GestureEvent::Pan {
                    position: state.pointer,
                    delta: Vec2::new(delta.x, delta.y),
                    fingers: 2,
                }));
                state.request_redraw();
            }
            WindowEvent::Focused(focused) => {
                state.focused = focused;
                state.push(InputEvent::FocusChanged(focused));
                if !focused {
                    state.pointer_inside = false;
                }
                state.request_redraw();
            }
            WindowEvent::HoveredFile(path) => {
                if state.drag_paths.is_empty() {
                    state.drag_paths.push(path);
                    state.push(InputEvent::DragDrop(DragDropEvent::Enter {
                        paths: state.drag_paths.clone(),
                        position: state.pointer,
                    }));
                } else {
                    state.drag_paths.push(path);
                    state.push(InputEvent::DragDrop(DragDropEvent::Over {
                        paths: state.drag_paths.clone(),
                        position: state.pointer,
                    }));
                }
                state.request_redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                if !state.drag_paths.is_empty() {
                    state.drag_paths.clear();
                    state.push(InputEvent::DragDrop(DragDropEvent::Leave));
                    state.request_redraw();
                }
            }
            WindowEvent::DroppedFile(path) => {
                // A drop does not necessarily follow a hover on every platform;
                // collect the paths reported for this session either way.
                state.drag_paths.push(path);
                let paths = std::mem::take(&mut state.drag_paths);
                state.push(InputEvent::DragDrop(DragDropEvent::Drop {
                    paths,
                    position: state.pointer,
                }));
                state.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                return self.render_window(event_loop, state);
            }
            _ => {}
        }
        true
    }
}

impl<A: App> ApplicationHandler for BackendApp<A> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.windows.is_empty() {
            return;
        }
        match self.create_window(event_loop, self.options.clone(), true) {
            Ok(_) => {
                self.request_all_redraw();
            }
            Err(error) => self.fail(event_loop, error),
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.windows.clear();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(mut state) = self.windows.remove(&window_id) else {
            return;
        };
        if state.gpu.window().id() != window_id {
            self.windows.insert(window_id, state);
            return;
        }
        let keep = self.dispatch_window_event(event_loop, &mut state, event);
        if keep {
            self.windows.insert(window_id, state);
        } else {
            if self.windows.is_empty() {
                event_loop.exit();
            } else {
                self.request_all_redraw();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        self.drain_tray();
        // A background resource finished. Redraw every window; each runtime
        // reads its own resource table and ignores the event if nothing it
        // declared changed.
        self.request_all_redraw();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.drain_tray();
        let now = Instant::now();
        let mut wake_at: Option<Instant> = None;
        for state in self.windows.values_mut() {
            if let Some(deadline) = state.next_frame_at {
                if now >= deadline {
                    state.next_frame_at = None;
                    state.request_redraw();
                } else {
                    wake_at = Some(wake_at.map_or(deadline, |earliest| earliest.min(deadline)));
                }
            }
        }
        match wake_at {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

/// Runs an application until its last window closes.
///
/// The tray, when [`WindowOptions::tray`] is set, is registered before the
/// first frame and torn down when the loop exits.
pub fn run<A: App + 'static>(app: A, options: WindowOptions) -> Result<()> {
    let mut builder: winit::event_loop::EventLoopBuilder<()> = EventLoop::with_user_event();
    #[cfg(unix)]
    if options.force_x11 {
        use winit::platform::x11::EventLoopBuilderExtX11 as _;
        builder.with_x11();
    }
    let event_loop: EventLoop<()> = builder.build().context("creating the winit event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let texts = Arc::new(TextEngine::new());
    let tray_menu = options.tray.clone();
    let mut backend = BackendApp::new(app, options, texts, proxy.clone());
    if let Some(menu) = tray_menu {
        let wake: tray::WakeCallback = {
            let proxy = proxy.clone();
            Arc::new(move || {
                let _ = proxy.send_event(());
            })
        };
        backend.install_tray(menu, Some(wake));
    }
    event_loop
        .run_app(&mut backend)
        .context("running the winit event loop")?;

    if let Some(error) = backend.error {
        Err(error)
    } else {
        Ok(())
    }
}

/// Translates one winit touch sample into the framework event stream.
///
/// Returns true when the frame needs to be redrawn. Touch samples also move
/// the logical pointer, so a tap presses and releases the control under the
/// finger exactly like a mouse click; hover is suppressed by the runtime for
/// touch input.
fn handle_touch(state: &mut WindowState, touch: WinitTouch) -> bool {
    let scale = state.gpu.scale_factor().max(0.01);
    let point = Point::new(
        touch.location.x as f32 / scale,
        touch.location.y as f32 / scale,
    );
    let phase = touch_phase(touch.phase);
    state.pointer = point;
    state.pointer_kind = PointerKind::Touch;
    // Some platforms also deliver the touch as an emulated pointer. Ignore
    // those for a moment so one tap cannot click twice.
    state.mouse_guard = Some(MouseGuard {
        until: Instant::now() + TOUCH_MOUSE_GUARD,
        touched: point,
    });
    state.show_cursor(true);
    if phase != TouchPhase::Cancelled {
        state.pointer_inside = true;
    }
    state.push(InputEvent::Touch {
        id: touch.id,
        phase,
        position: point,
        force: touch.force.map(|force| force.normalized() as f32),
    });
    true
}

fn touch_phase(phase: WinitTouchPhase) -> TouchPhase {
    match phase {
        WinitTouchPhase::Started => TouchPhase::Started,
        WinitTouchPhase::Moved => TouchPhase::Moved,
        WinitTouchPhase::Ended => TouchPhase::Ended,
        WinitTouchPhase::Cancelled => TouchPhase::Cancelled,
    }
}

/// Converts an incremental platform pinch into the framework's gesture event.
///
/// winit reports a per-event magnification delta (positive means zoom in), not
/// a scale factor, so the event is translated to a `scale` of `1 + delta`.
/// Cancelled and started phases carry no meaningful magnitude.
fn pinch_gesture(center: Point, delta: f64, phase: WinitTouchPhase) -> Option<GestureEvent> {
    if phase == WinitTouchPhase::Cancelled || !delta.is_finite() || delta.abs() < 1e-4 {
        return None;
    }
    Some(GestureEvent::Pinch {
        center,
        scale: (1.0 + delta) as f32,
    })
}

fn mouse_button(button: WinitMouseButton) -> MouseButton {
    match button {
        WinitMouseButton::Left => MouseButton::Left,
        WinitMouseButton::Right => MouseButton::Right,
        WinitMouseButton::Middle => MouseButton::Middle,
        WinitMouseButton::Back => MouseButton::Other(3),
        WinitMouseButton::Forward => MouseButton::Other(4),
        WinitMouseButton::Other(other) => MouseButton::Other(other),
    }
}

fn map_key(key: &WinitKey) -> Option<Key> {
    let named = match key {
        WinitKey::Named(named) => named,
        WinitKey::Character(text) => {
            return Some(Key::Character(text.to_string()));
        }
        _ => return None,
    };
    let key = match named {
        NamedKey::Tab => Key::Tab,
        NamedKey::Enter => Key::Enter,
        NamedKey::Escape => Key::Escape,
        NamedKey::Backspace => Key::Backspace,
        NamedKey::Delete => Key::Delete,
        NamedKey::Home => Key::Home,
        NamedKey::End => Key::End,
        NamedKey::ArrowLeft => Key::ArrowLeft,
        NamedKey::ArrowRight => Key::ArrowRight,
        NamedKey::ArrowUp => Key::ArrowUp,
        NamedKey::ArrowDown => Key::ArrowDown,
        NamedKey::PageUp => Key::PageUp,
        NamedKey::PageDown => Key::PageDown,
        NamedKey::Space => Key::Space,
        // Function keys have no dedicated `Key` variant; expose their standard
        // names so applications can bind IDE shortcuts such as F12.
        NamedKey::F1 => Key::Other("F1".into()),
        NamedKey::F2 => Key::Other("F2".into()),
        NamedKey::F3 => Key::Other("F3".into()),
        NamedKey::F4 => Key::Other("F4".into()),
        NamedKey::F5 => Key::Other("F5".into()),
        NamedKey::F6 => Key::Other("F6".into()),
        NamedKey::F7 => Key::Other("F7".into()),
        NamedKey::F8 => Key::Other("F8".into()),
        NamedKey::F9 => Key::Other("F9".into()),
        NamedKey::F10 => Key::Other("F10".into()),
        NamedKey::F11 => Key::Other("F11".into()),
        NamedKey::F12 => Key::Other("F12".into()),
        _ => return None,
    };
    Some(key)
}

fn modifiers_from_winit(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        logo: state.super_key(),
    }
}

fn winit_cursor(cursor: CursorIcon) -> WinitCursorIcon {
    match cursor {
        CursorIcon::Default => WinitCursorIcon::Default,
        CursorIcon::Pointer => WinitCursorIcon::Pointer,
        CursorIcon::Text => WinitCursorIcon::Text,
        CursorIcon::Grab => WinitCursorIcon::Grab,
        CursorIcon::Grabbing => WinitCursorIcon::Grabbing,
        CursorIcon::Crosshair => WinitCursorIcon::Crosshair,
        CursorIcon::NotAllowed => WinitCursorIcon::NotAllowed,
        CursorIcon::ResizeHorizontal => WinitCursorIcon::EwResize,
        CursorIcon::ResizeVertical => WinitCursorIcon::NsResize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_platform_touch_phase_has_a_framework_phase() {
        assert_eq!(touch_phase(WinitTouchPhase::Started), TouchPhase::Started);
        assert_eq!(touch_phase(WinitTouchPhase::Moved), TouchPhase::Moved);
        assert_eq!(touch_phase(WinitTouchPhase::Ended), TouchPhase::Ended);
        assert_eq!(
            touch_phase(WinitTouchPhase::Cancelled),
            TouchPhase::Cancelled
        );
    }

    #[test]
    fn a_pinch_delta_becomes_a_multiplicative_scale() {
        let center = Point::new(120.0, 80.0);
        let gesture = pinch_gesture(center, 0.25, WinitTouchPhase::Moved).expect("pinch");
        match gesture {
            GestureEvent::Pinch { center: at, scale } => {
                assert_eq!(at, center);
                assert!((scale - 1.25).abs() < 1e-5, "scale was {scale}");
            }
            other => panic!("expected a pinch, got {other:?}"),
        }

        let out = pinch_gesture(center, -0.1, WinitTouchPhase::Moved).expect("pinch out");
        match out {
            GestureEvent::Pinch { scale, .. } => assert!((scale - 0.9).abs() < 1e-5),
            other => panic!("expected a pinch, got {other:?}"),
        }
    }

    #[test]
    fn the_mouse_guard_only_swallows_events_that_mirror_a_touch() {
        let now = Instant::now();
        let touched = Point::new(120.0, 80.0);
        let guard = MouseGuard {
            until: now + TOUCH_MOUSE_GUARD,
            touched,
        };
        assert!(
            guard.matches(Point::new(121.0, 81.5), now),
            "an emulated pointer at the touch position must be dropped"
        );
        assert!(
            !guard.matches(Point::new(300.0, 80.0), now),
            "a real mouse elsewhere must still work"
        );
        assert!(
            !guard.matches(touched, now + TOUCH_MOUSE_GUARD),
            "the guard must expire"
        );
    }

    #[test]
    fn a_cancelled_or_empty_pinch_is_not_reported() {
        let center = Point::ZERO;
        assert_eq!(pinch_gesture(center, 0.5, WinitTouchPhase::Cancelled), None);
        assert_eq!(pinch_gesture(center, 0.0, WinitTouchPhase::Moved), None);
        assert_eq!(
            pinch_gesture(center, f64::NAN, WinitTouchPhase::Moved),
            None
        );
    }
}
