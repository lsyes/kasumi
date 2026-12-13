//! Per-frame context shared by the runtime and the `Ui` facade.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use kasumi_core::{GestureEvent, Id, InputState, Key, Modifiers, Point};
use kasumi_paint::TextEngine;
use kasumi_state::{ResourceStore, StateStore};
use kasumi_tree::{ScrollbarGeometry, Tree};

use crate::response::{Response, ResponseFlags};
use crate::runtime::ClipboardAction;
use crate::theme::Theme;
use crate::touch::TouchState;
use crate::window::{WindowAction, WindowInfo};

#[derive(Debug, Clone)]
pub(crate) struct KeyPress {
    pub key: Key,
    pub modifiers: Modifiers,
    pub repeat: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ScrollDrag {
    pub geometry: ScrollbarGeometry,
}

pub(crate) struct Cx {
    pub tree: Tree,
    pub state: Rc<StateStore>,
    pub resources: ResourceStore,
    pub texts: Arc<TextEngine>,
    pub theme: Theme,
    pub window: WindowInfo,
    pub windows: Vec<WindowInfo>,
    pub window_actions: Vec<WindowAction>,
    pub input: InputState,
    pub delta_time: f32,
    pub hovered: Option<Id>,
    pub active: Option<Id>,
    pub focused: Option<Id>,
    pub clicked: Option<Id>,
    pub released: Option<Id>,
    pub context_clicked: Option<Id>,
    pub pointer_down: bool,
    pub dragging: bool,
    pub repaint: bool,
    pub animations_running: bool,
    pub state_paths: HashMap<Id, Rc<str>>,
    #[cfg(debug_assertions)]
    pub seen_ids: HashMap<Id, &'static str>,
    pub frame: u64,
    pub keys: Vec<KeyPress>,
    /// Tray activations delivered by the backend for this frame.
    pub tray_events: Vec<crate::tray::TrayEvent>,
    /// The tray's status as of this frame.
    pub tray_status: crate::tray::TrayStatus,
    /// A menu replacement requested during this frame.
    pub tray_menu: Option<crate::tray::TrayMenu>,
    /// Menus retained by owner id. A menu stays here while it animates out.
    pub menus: std::collections::HashMap<Id, crate::widgets::MenuState>,
    /// Owner of the menu that currently has the keyboard.
    pub menu_top: Option<Id>,
    /// Selection produced by keyboard activation, consumed by the next frame.
    pub pending_menu_selection: Option<crate::widgets::MenuSelection>,
    /// Monotonic counter used to order menus opened in the same frame.
    pub menu_seq: u64,
    pub clipboard_action: Option<ClipboardAction>,
    pub clipboard_target: Option<Id>,
    pub scroll_drag: Option<ScrollDrag>,
    pub last_click: Option<(Id, f64, u8)>,
    /// Retained touch recognition: fingers, tap timers and fling momentum.
    pub touch: TouchState,
    /// Gestures recognized during this frame, visible to `Ui::gestures`.
    pub gestures: Vec<GestureEvent>,
    /// File drag-and-drop steps delivered for this frame.
    pub drag_drop_events: Vec<kasumi_core::DragDropEvent>,
    /// Paths currently hovering over the window, if a drag is in progress.
    pub drag_hover_paths: Vec<std::path::PathBuf>,
    /// True while a platform drag is over the window.
    pub drag_over: bool,
    /// Last completed multi-tap this frame: target and tap count.
    pub multi_tap: Option<(Id, u8)>,
    pub(crate) transitions: crate::transition::TransitionStore,
}

impl Cx {
    pub fn response(&self, id: Id) -> Response {
        let rect = self.tree.visual_rect_of(id);
        let mut flags = ResponseFlags::default();
        if self.hovered == Some(id) {
            flags.insert(ResponseFlags::HOVERED);
        }
        if self.active == Some(id) && self.pointer_down {
            flags.insert(ResponseFlags::PRESSED);
        }
        if self.clicked == Some(id) {
            flags.insert(ResponseFlags::CLICKED);
        }
        if self.released == Some(id) {
            flags.insert(ResponseFlags::RELEASED);
        }
        if self.focused == Some(id) {
            flags.insert(ResponseFlags::FOCUSED);
        }
        if self.dragging && self.active == Some(id) {
            flags.insert(ResponseFlags::DRAGGED);
        }
        if self.context_clicked == Some(id) {
            flags.insert(ResponseFlags::CONTEXT_CLICKED);
        }
        let touch = self.input.pointer_kind == kasumi_core::PointerKind::Touch;
        if touch
            && (self.clicked == Some(id) || self.active == Some(id) || self.released == Some(id))
        {
            flags.insert(ResponseFlags::TOUCHED);
        }
        if self
            .multi_tap
            .is_some_and(|(target, count)| target == id && count >= 2)
        {
            flags.insert(ResponseFlags::MULTI_TAP);
        }
        if self
            .tree
            .node_by_id(id)
            .map(|node| node.changed)
            .unwrap_or(false)
        {
            flags.insert(ResponseFlags::CHANGED);
        }
        let scroll = self
            .tree
            .node_by_id(id)
            .map(|node| node.scroll.offset)
            .unwrap_or(Point::ZERO);
        Response::new(id, rect, flags).with_scroll_offset(scroll)
    }

    pub fn viewport(&self) -> kasumi_core::Size {
        self.tree.viewport()
    }
}
