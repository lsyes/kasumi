//! Input state for one frame.
//!
//! The backend translates window events into a fresh `InputState` per frame.
//! The runtime consumes the events, updates persistent interaction state, and
//! discards the list before calling `view`.

use crate::geometry::{Point, Size, Vec2};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub logo: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
    Other(u16),
}

/// Named keys the framework understands. Printable text arrives separately as
/// `InputEvent::Text`, which keeps IME and keyboard layout handling out of the
/// widget layer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    Tab,
    BackTab,
    Enter,
    Escape,
    Backspace,
    Delete,
    Home,
    End,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    PageUp,
    PageDown,
    Space,
    /// A printable key, independent of the text produced. Shortcut handling
    /// uses this because Ctrl/Command combinations do not produce `Text`.
    Character(String),
    Other(String),
}

/// Phase of one finger on a touch surface.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TouchPhase {
    /// The finger touched the surface. A new `id` starts here.
    #[default]
    Started,
    /// The finger moved while still touching.
    Moved,
    /// The finger lifted.
    Ended,
    /// The platform stopped tracking the finger (focus loss, palm rejection,
    /// a system gesture taking over). No tap or click may be produced.
    Cancelled,
}

/// Which device last drove the pointer position.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerKind {
    #[default]
    Mouse,
    Touch,
    Pen,
}

/// A gesture recognized either by the runtime from raw touches or reported by
/// the platform (macOS/iOS pinch, rotation and pan).
///
/// Gestures are informational: they never replace the pointer events the
/// runtime synthesizes for widgets, so a control keeps working under a finger
/// while an application also observes the gesture stream through
/// `Ui::gestures`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GestureEvent {
    /// A completed tap. `count` is 2 for a double tap and 3 for a triple tap
    /// inside the double-tap window.
    Tap { position: Point, count: u8 },
    /// A finger stayed still for the long-press delay. The runtime also
    /// reports it as a context click so context menus work under a finger.
    LongPress { position: Point },
    /// A drag that moved past the touch slop. `delta` is the movement since the
    /// previous frame, not since the gesture began; `fingers` distinguishes a
    /// one-finger drag from a two-finger pan.
    Pan {
        position: Point,
        delta: Vec2,
        fingers: u8,
    },
    /// Two fingers changed their distance. `scale` is the incremental
    /// magnification relative to the previous frame, so `1.0` means no change.
    Pinch { center: Point, scale: f32 },
    /// Two fingers rotated. `delta` is the incremental angle in radians.
    Rotate { center: Point, delta: f32 },
}

/// One step of a platform file drag-and-drop session.
///
/// Backends translate their native drag protocols (Windows `WM_DROPFILES`,
/// X11/Wayland `text/uri-list`, macOS dragging destinations) into this enum.
/// Paths are file system paths; a platform that drops something that is not a
/// file (a URL, a virtual file) either skips the drag or reports it with
/// [`DragDropEvent::DroppedText`].
#[derive(Debug, Clone, PartialEq)]
pub enum DragDropEvent {
    /// A drag entered the window, or the set of hovered files changed.
    Enter {
        paths: Vec<std::path::PathBuf>,
        position: Point,
    },
    /// The pointer moved while files are hovering. Not every platform reports
    /// intermediate positions, so this is informational.
    Over {
        paths: Vec<std::path::PathBuf>,
        position: Point,
    },
    /// The drag left the window or was cancelled by the source.
    Leave,
    /// Files were dropped at `position` inside the window.
    Drop {
        paths: Vec<std::path::PathBuf>,
        position: Point,
    },
    /// The source dropped plain text instead of files. Only emitted when the
    /// platform distinguishes the two; a normal text paste uses
    /// [`InputEvent::Paste`].
    DroppedText { text: String, position: Point },
}

impl DragDropEvent {
    /// The hovered or dropped paths, if this step carries any.
    pub fn paths(&self) -> &[std::path::PathBuf] {
        match self {
            Self::Enter { paths, .. } | Self::Over { paths, .. } | Self::Drop { paths, .. } => {
                paths
            }
            Self::Leave | Self::DroppedText { .. } => &[],
        }
    }

    /// True when the drag session ended (dropped, left or cancelled).
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Drop { .. } | Self::Leave)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    PointerMoved(Point),
    PointerDown {
        position: Point,
        button: MouseButton,
    },
    PointerUp {
        position: Point,
        button: MouseButton,
    },
    PointerLeft,
    /// Cancels the pointer interaction without activating anything.
    ///
    /// Touch uses this when a press turns into a scroll or a multi-touch
    /// gesture, and backends use it when the system takes the pointer away.
    /// Unlike `PointerUp`, no `released` or `clicked` is reported.
    PointerCancel,
    /// A wheel/touchpad scroll. `line_delta` distinguishes a discrete wheel
    /// notch from an already-smooth pixel delta; `delta` is the equivalent
    /// movement in logical pixels.
    Scroll {
        delta: Vec2,
        line_delta: Option<Vec2>,
    },
    /// A scroll with the platform event timestamp. Backends use this variant
    /// so several events coalesced into one frame retain their real intervals.
    ScrollAt {
        delta: Vec2,
        line_delta: Option<Vec2>,
        time: f64,
    },
    KeyDown {
        key: Key,
        repeat: bool,
    },
    KeyUp {
        key: Key,
    },
    Text(String),
    /// Text read from the platform clipboard by the backend.
    Paste(String),
    /// Clipboard text explicitly routed to a text input. Used by context-menu
    /// paste so focus moving to the menu item cannot redirect the insertion.
    PasteTo {
        target: crate::Id,
        text: String,
    },
    /// Active IME composition. The cursor offsets are byte offsets into
    /// `text`, when the input method provides them.
    ImePreedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    ModifiersChanged(Modifiers),
    FocusChanged(bool),
    /// One finger touched, moved, lifted or was cancelled. The runtime assigns
    /// no widget semantics to raw touches; it recognizes taps, drags and
    /// multi-touch gestures and feeds the existing pointer path so every
    /// widget works unchanged.
    Touch {
        id: u64,
        phase: TouchPhase,
        position: Point,
        /// Contact pressure when the platform reports it.
        force: Option<f32>,
    },
    /// A gesture reported by the platform rather than recognized from touches.
    Gesture(GestureEvent),
    /// One step of a file drag-and-drop session.
    DragDrop(DragDropEvent),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InputState {
    /// Seconds since application start, used for animations.
    pub time: f64,
    pub viewport: Size,
    pub scale_factor: f32,
    pub pointer: Point,
    pub pointer_inside: bool,
    /// Device that produced the current `pointer` position. Touch input never
    /// hovers, so backends and widgets use this to tell a finger from a mouse.
    pub pointer_kind: PointerKind,
    pub modifiers: Modifiers,
    pub events: Vec<InputEvent>,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            time: 0.0,
            viewport: Size::new(800.0, 600.0),
            scale_factor: 1.0,
            pointer: Point::ZERO,
            pointer_inside: true,
            pointer_kind: PointerKind::Mouse,
            modifiers: Modifiers::default(),
            events: Vec::new(),
        }
    }
}

impl InputState {
    /// Takes the events collected for this frame. Called once by the runtime.
    pub fn take_events(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn is_shift_down(&self) -> bool {
        self.modifiers.shift
    }
}
