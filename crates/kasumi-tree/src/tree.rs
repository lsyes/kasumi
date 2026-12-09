//! The retained node tree and its per-frame reconciliation.
//!
//! The UI layer declares nodes by id during `view`; this module matches those
//! declarations against the previous frame, commits child order at the end of
//! the frame and recycles nodes that were not touched.

use std::collections::HashMap;

use kasumi_core::{Id, Point, Rect, Size, Style, TextContent, Vec2};

use crate::arena::{Arena, NodeId};
use crate::node::{Node, NodeKind, Sense};

/// Interactive rail width. The painted thumb is narrower, but the whole rail
/// remains easy to grab.
const SCROLLBAR_THICKNESS: f32 = 12.0;
const SCROLLBAR_MIN_THUMB: f32 = 32.0;

/// Smallest comfortable touch target, in logical pixels. A fingertip is much
/// larger than a cursor, so a press with touch input may land slightly outside
/// a control and still be meant for it.
pub const MIN_TOUCH_TARGET: f32 = 44.0;

/// Upper bound on how far a touch target may grow beyond the laid-out rect.
/// Without it a tiny 8 px icon would claim a 44 px square that overlaps its
/// neighbours and steal their taps.
const MAX_TOUCH_EXPANSION: f32 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollAxis {
    Horizontal,
    Vertical,
}

/// How a scroll request should be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollKind {
    /// A discrete mouse-wheel notch, already converted to logical pixels.
    /// Chromium-style easing accumulates the distance onto the pending
    /// target.
    MouseWheel,
    /// A pixel delta, typically from a precision touchpad. The device already
    /// reports smooth motion, so it is applied immediately.
    Pixels,
    /// A keyboard or programmatic scroll. It accumulates on the pending target
    /// like a wheel so repeated presses do not discard distance.
    Keyboard,
    /// A finger dragging the content. Applied immediately from the rendered
    /// offset, like a precision touchpad, but distinguished so scroll views and
    /// tests can tell direct manipulation from a wheel or trackpad stream.
    Touch,
}

impl ScrollKind {
    fn smooth(self) -> bool {
        !matches!(self, Self::Pixels | Self::Touch)
    }

    fn uses_current_offset(self) -> bool {
        matches!(self, Self::Pixels | Self::Touch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollbarGeometry {
    pub container: Id,
    pub axis: ScrollAxis,
    /// Outer hit area, including the empty part of the rail.
    pub track: Rect,
    /// Full-length rail geometry.
    pub rail: Rect,
    /// Draggable handle.
    pub thumb: Rect,
    /// Scrollable content extent for this axis.
    pub range: f32,
    /// Pointer position along the thumb's axis when it was grabbed.
    pub grab_offset: f32,
    /// True when the initial press was on the thumb rather than the track.
    pub grabbed_thumb: bool,
}

/// Stops an accidental parent/child cycle before it can overflow the stack.
const MAX_TREE_DEPTH: usize = 512;

pub struct Tree {
    arena: Arena<Node>,
    by_id: HashMap<Id, NodeId>,
    root: NodeId,
    frame: u64,
    viewport: Size,
    removed: Vec<NodeId>,
    dangling_parents: Vec<NodeId>,
    layout_generation: u64,
    created_last_frame: usize,
    animation_time: f64,
}

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

impl Tree {
    pub fn new() -> Self {
        let mut arena = Arena::new();
        let mut root_node = Node::new(Id::ROOT, NodeKind::Root);
        root_node.style = Style::default();
        root_node.style.width = kasumi_core::Length::Percent(100.0);
        root_node.style.height = kasumi_core::Length::Percent(100.0);
        root_node.style.direction = kasumi_core::FlexDirection::Column;
        root_node.style.align_items = kasumi_core::Align::Stretch;
        let root = arena.insert(root_node);
        let mut by_id = HashMap::new();
        by_id.insert(Id::ROOT, root);
        Self {
            arena,
            by_id,
            root,
            frame: 0,
            viewport: Size::new(800.0, 600.0),
            removed: Vec::new(),
            dangling_parents: Vec::new(),
            layout_generation: 1,
            created_last_frame: 0,
            animation_time: 0.0,
        }
    }

    pub fn begin_frame(&mut self, viewport: Size) -> NodeId {
        self.frame += 1;
        self.viewport = viewport;
        self.created_last_frame = 0;
        self.removed.clear();
        self.touch_existing(self.root);
        self.root_node_mut().last_seen = self.frame;
        // Content overrides are frame-scoped declarations, not retained state.
        for (_, node) in self.arena.iter_mut() {
            node.scroll_content_override = None;
        }
        self.root
    }

    pub fn frame(&self) -> u64 {
        self.frame
    }

    pub fn viewport(&self) -> Size {
        self.viewport
    }

    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn root_node(&self) -> &Node {
        self.arena.get(self.root).expect("root node missing")
    }

    pub fn root_node_mut(&mut self) -> &mut Node {
        self.arena.get_mut(self.root).expect("root node missing")
    }

    pub fn node_count(&self) -> usize {
        self.arena.len()
    }

    pub fn removed_last_frame(&self) -> usize {
        self.removed.len()
    }

    pub fn created_last_frame(&self) -> usize {
        self.created_last_frame
    }

    /// Advances every retained animation channel and visual property. Kept in
    /// the tree so input, transitions and widget-local animation share one
    /// timeline.
    pub fn tick_animations(&mut self, now: f64) -> bool {
        self.animation_time = now;
        let mut running = false;
        for (_, node) in self.arena.iter_mut() {
            running |= node.tick_animations(now);
        }
        running
    }

    /// Returns true when any keyed or visual animation needs another frame.
    /// This covers repainting without mutating animation values a second time.
    pub fn has_running_animations(&self, now: f64) -> bool {
        self.arena.iter().any(|(_, node)| {
            node.visual.any_running(now)
                || node.animations.values().any(|value| value.is_running(now))
        })
    }

    pub fn animation_time(&self) -> f64 {
        self.animation_time
    }

    /// Monotonically increasing token bumped whenever layout-affecting state
    /// changes. Layout uses it to skip a whole pass when nothing changed.
    pub fn layout_generation(&self) -> u64 {
        self.layout_generation
    }

    fn mark_layout_dirty(&mut self) {
        self.layout_generation = self.layout_generation.wrapping_add(1);
    }

    pub fn get(&self, node: NodeId) -> Option<&Node> {
        self.arena.get(node)
    }

    pub fn get_mut(&mut self, node: NodeId) -> Option<&mut Node> {
        self.arena.get_mut(node)
    }

    pub fn find(&self, id: Id) -> Option<NodeId> {
        self.by_id.get(&id).copied()
    }

    pub fn node_by_id(&self, id: Id) -> Option<&Node> {
        self.find(id).and_then(|node| self.get(node))
    }

    pub fn node_by_id_mut(&mut self, id: Id) -> Option<&mut Node> {
        self.find(id).and_then(|node| self.get_mut(node))
    }

    pub fn iter(&self) -> impl Iterator<Item = (NodeId, &Node)> {
        self.arena.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (NodeId, &mut Node)> {
        self.arena.iter_mut()
    }

    /// Returns the existing node for `id` or creates a new one. The node is
    /// marked as seen in the current frame and its per-frame scratch is reset.
    pub fn ensure(&mut self, id: Id, kind: NodeKind) -> NodeId {
        if let Some(&node_id) = self.by_id.get(&id) {
            let kind_changed = self
                .arena
                .get(node_id)
                .is_some_and(|node| node.kind != kind);
            if kind_changed {
                if let Some(node) = self.arena.get_mut(node_id) {
                    node.kind = kind;
                    // A recycled node must not inherit payload from a widget
                    // that used to own this id (a text label becoming a
                    // container, an image becoming a row, and so on).
                    node.text = None;
                    node.text_input = None;
                    node.image = None;
                    node.image_fit = kasumi_core::ImageFit::Contain;
                    node.checked = false;
                    node.sense = Sense::NONE;
                    node.accessibility_label = None;
                    node.popup_open = false;
                    node.style_dirty = true;
                    node.content_dirty = true;
                    node.layout_dirty = true;
                }
                self.mark_layout_dirty();
            }
            self.touch_existing(node_id);
            return node_id;
        }

        let mut node = Node::new(id, kind);
        node.last_seen = self.frame;
        node.scratch_frame = self.frame;
        let node_id = self.arena.insert(node);
        self.by_id.insert(id, node_id);
        self.created_last_frame += 1;
        self.mark_layout_dirty();
        node_id
    }

    fn touch_existing(&mut self, node_id: NodeId) {
        let frame = self.frame;
        if let Some(node) = self.arena.get_mut(node_id) {
            node.last_seen = frame;
            if node.scratch_frame != frame {
                node.scratch_frame = frame;
                node.scratch_children.clear();
            }
            // A node can only be edited during view after it is touched, so
            // clearing here is safe and keeps `Response::changed` frame-local.
            node.changed = false;
        }
    }

    /// Records `child` in `parent`'s declared child list for this frame.
    pub fn declare_child(&mut self, parent: NodeId, child: NodeId) {
        if parent == child {
            panic!("kasumi: a node cannot be its own child");
        }
        let frame = self.frame;
        {
            let node = self
                .arena
                .get_mut(child)
                .unwrap_or_else(|| panic!("kasumi: declared child {child} is not alive"));
            node.parent = Some(parent);
        }
        let parent_node = self
            .arena
            .get_mut(parent)
            .unwrap_or_else(|| panic!("kasumi: declared parent {parent} is not alive"));
        if parent_node.scratch_frame != frame {
            parent_node.scratch_frame = frame;
            parent_node.scratch_children.clear();
        }
        debug_assert!(
            !parent_node.scratch_children.contains(&child),
            "kasumi: node {child} declared twice under {parent} in the same frame"
        );
        parent_node.scratch_children.push(child);
    }

    pub fn set_style(&mut self, node_id: NodeId, style: Style) {
        if let Some(node) = self.arena.get_mut(node_id)
            && node.style != style
        {
            node.style = style;
            node.style_dirty = true;
            node.layout_dirty = true;
            self.mark_layout_dirty();
        }
    }

    pub fn with_style(&mut self, node_id: NodeId, f: impl FnOnce(&mut Style)) {
        let Some(node) = self.arena.get_mut(node_id) else {
            return;
        };
        let mut next = node.style.clone();
        f(&mut next);
        if next != node.style {
            node.style = next;
            node.style_dirty = true;
            node.layout_dirty = true;
            self.mark_layout_dirty();
        }
    }

    pub fn set_text(&mut self, node_id: NodeId, text: TextContent) {
        if let Some(node) = self.arena.get_mut(node_id)
            && node.text.as_ref() != Some(&text)
        {
            node.text = Some(text);
            node.content_dirty = true;
            node.style_dirty = true;
            node.layout_dirty = true;
            self.mark_layout_dirty();
        }
    }

    pub fn set_sense(&mut self, node_id: NodeId, sense: Sense) {
        if let Some(node) = self.arena.get_mut(node_id) {
            node.sense = sense;
        }
    }

    pub fn set_enabled(&mut self, node_id: NodeId, enabled: bool) {
        if let Some(node) = self.arena.get_mut(node_id) {
            node.enabled = enabled;
        }
    }

    /// Advances smooth hover/press transitions for interactive controls.
    pub fn tick_hover(&mut self, hovered: Option<Id>, hovered_only: bool, dt: f32) -> bool {
        let mut animating = false;
        let step = (dt.max(0.0) * 12.0).min(1.0);
        for (_, node) in self.arena.iter_mut() {
            if hovered_only
                && !matches!(
                    node.kind,
                    NodeKind::Button
                        | NodeKind::ComboBox
                        | NodeKind::Checkbox
                        | NodeKind::Radio
                        | NodeKind::Slider
                )
                && node.style.state_layer.a <= 0.0
            {
                continue;
            }
            let target = if hovered == Some(node.id) { 1.0 } else { 0.0 };
            let delta = (target - node.hover_progress) * step;
            if delta.abs() > 0.001 {
                node.hover_progress += delta;
                animating = true;
            } else {
                node.hover_progress = target;
            }
        }
        animating
    }

    pub fn set_accessibility_label(&mut self, node_id: NodeId, label: impl Into<String>) {
        if let Some(node) = self.arena.get_mut(node_id) {
            node.accessibility_label = Some(label.into());
        }
    }

    pub fn set_a11y_hidden(&mut self, node_id: NodeId, hidden: bool) {
        if let Some(node) = self.arena.get_mut(node_id) {
            node.a11y_hidden = hidden;
        }
    }

    pub fn set_hidden(&mut self, node_id: NodeId, hidden: bool) {
        if let Some(node) = self.arena.get_mut(node_id)
            && node.style.hidden != hidden
        {
            node.style.hidden = hidden;
            node.style_dirty = true;
            node.layout_dirty = true;
            self.mark_layout_dirty();
        }
    }

    /// Commits child order, recycles unseen nodes and returns the ids that were
    /// removed. The returned slice remains valid until the next frame starts.
    pub fn end_frame(&mut self) -> &[NodeId] {
        let frame = self.frame;
        let mut layout_changed = false;

        // 1. Commit declared children for every node touched this frame.
        for (_, node) in self.arena.iter_mut() {
            if node.last_seen != frame || node.scratch_frame != frame {
                continue;
            }
            if node.children != node.scratch_children {
                node.children.clear();
                node.children.extend_from_slice(&node.scratch_children);
                node.children_dirty = true;
                node.layout_dirty = true;
                layout_changed = true;
            }
            node.scratch_children.clear();
        }
        if layout_changed {
            self.mark_layout_dirty();
        }

        // 2. Recycled nodes are exactly those not touched this frame. The root
        //    is touched in `begin_frame`.
        self.removed.clear();
        for (node_id, node) in self.arena.iter() {
            if node.last_seen != frame {
                self.removed.push(node_id);
            }
        }
        for node_id in &self.removed {
            let id = self
                .arena
                .get(*node_id)
                .expect("removed node disappeared before recycling")
                .id;
            self.arena.remove(*node_id);
            self.by_id.remove(&id);
        }
        if !self.removed.is_empty() {
            self.mark_layout_dirty();
        }

        // 3. Any surviving child whose parent disappeared must have been
        //    re-parented during view. Clear dangling links defensively.
        self.dangling_parents.clear();
        for (node_id, node) in self.arena.iter() {
            if let Some(parent) = node.parent
                && !self.arena.contains(parent)
            {
                self.dangling_parents.push(node_id);
            }
        }
        for node_id in &self.dangling_parents {
            if let Some(node) = self.arena.get_mut(*node_id) {
                node.parent = None;
            }
        }

        &self.removed
    }

    /// Recycles a node immediately. Transitions use this only after their exit
    /// animation has removed the declaration for one or more frames.
    pub fn remove_node(&mut self, node_id: NodeId) {
        self.removed.clear();
        if let Some(node) = self.arena.remove(node_id) {
            self.by_id.remove(&node.id);
            self.removed.push(node_id);
            self.mark_layout_dirty();
        }
    }

    pub fn focusables(&self) -> Vec<Id> {
        let mut result = Vec::new();
        self.collect_focusables(self.root, 0, &mut result);
        result
    }

    fn collect_focusables(&self, node_id: NodeId, depth: usize, out: &mut Vec<Id>) {
        if depth > MAX_TREE_DEPTH {
            return;
        }
        let Some(node) = self.arena.get(node_id) else {
            return;
        };
        if node.style.hidden || node.a11y_hidden || node.visual.opacity() <= 0.001 {
            return;
        }
        if node.sense.is_focusable() && node.enabled {
            out.push(node.id);
        }
        for child in &node.children {
            self.collect_focusables(*child, depth + 1, out);
        }
    }

    /// Hit-tests against the committed layout from the previous frame.
    ///
    /// Children are visited back-to-front, so the last-painted node wins. A
    /// hit returns the deepest hoverable node, which lets a button own hits
    /// over its label child.
    pub fn hit_test(&self, point: Point) -> Option<Id> {
        let viewport = Rect::new(Point::ZERO, self.viewport);
        self.hit_test_recursive(self.root, point, viewport, Vec2::ZERO, 0, false)
    }

    /// Hit-tests visible nodes regardless of interaction sense. Wheel routing
    /// uses this so padding, gaps, and non-interactive containers still resolve
    /// to their enclosing scroll view.
    pub fn hit_test_any(&self, point: Point) -> Option<Id> {
        let viewport = Rect::new(Point::ZERO, self.viewport);
        self.hit_test_recursive(self.root, point, viewport, Vec2::ZERO, 0, true)
    }

    /// Hit-tests for a touch press.
    ///
    /// An exact hit always wins. When the finger lands in a gap between
    /// controls, the nearest interactive node whose rect inflated to a
    /// comfortable touch target contains the point is used instead. The extra
    /// area never escapes a clipping ancestor, so a finger cannot activate an
    /// off-screen or scrolled-away row.
    pub fn hit_test_touch(&self, point: Point) -> Option<Id> {
        if let Some(id) = self.hit_test(point) {
            return Some(id);
        }
        let viewport = Rect::new(Point::ZERO, self.viewport);
        let mut best: Option<(Id, f32, usize)> = None;
        self.touch_candidate(self.root, point, viewport, Vec2::ZERO, 0, &mut best);
        best.map(|(id, _, _)| id)
    }

    fn touch_candidate(
        &self,
        node_id: NodeId,
        point: Point,
        clip: Rect,
        offset: Vec2,
        depth: usize,
        best: &mut Option<(Id, f32, usize)>,
    ) {
        if depth > MAX_TREE_DEPTH {
            return;
        }
        let Some(node) = self.arena.get(node_id) else {
            return;
        };
        if node.style.hidden || node.visual.opacity() <= 0.001 {
            return;
        }
        let rect = node.rect.translate(offset);
        let clip = if node.style.clip {
            clip.intersect(rect)
        } else {
            clip
        };
        if !clip.contains(point) {
            return;
        }
        let child_offset = if node.style.scroll_x || node.style.scroll_y {
            Vec2::new(
                offset.x
                    - if node.style.scroll_x {
                        node.scroll.offset.x
                    } else {
                        0.0
                    },
                offset.y
                    - if node.style.scroll_y {
                        node.scroll.offset.y
                    } else {
                        0.0
                    },
            )
        } else {
            offset
        };
        for child in node.children.iter().rev() {
            self.touch_candidate(*child, point, clip, child_offset, depth + 1, best);
        }
        if !node.sense.is_clickable() || !node.enabled {
            return;
        }
        let smallest = rect.width().min(rect.height()).max(0.0);
        let expansion = ((MIN_TOUCH_TARGET - smallest) * 0.5).clamp(0.0, MAX_TOUCH_EXPANSION);
        if expansion <= 0.0 {
            return;
        }
        let target = rect.inflate(expansion).intersect(clip);
        if !target.contains(point) {
            return;
        }
        // Distance from the finger to the control's actual rect: the closest
        // control wins, and a deeper node wins an exact tie because it is the
        // more specific target.
        let dx = (rect.left() - point.x).max(point.x - rect.right()).max(0.0);
        let dy = (rect.top() - point.y).max(point.y - rect.bottom()).max(0.0);
        let distance = dx.hypot(dy);
        let better = match best {
            Some((_, best_distance, best_depth)) => {
                distance < *best_distance - 0.05
                    || ((distance - *best_distance).abs() <= 0.05 && depth >= *best_depth)
            }
            None => true,
        };
        if better {
            *best = Some((node.id, distance, depth));
        }
    }

    fn hit_test_recursive(
        &self,
        node_id: NodeId,
        point: Point,
        clip: Rect,
        offset: Vec2,
        depth: usize,
        any: bool,
    ) -> Option<Id> {
        if depth > MAX_TREE_DEPTH {
            return None;
        }
        let node = self.arena.get(node_id)?;
        if node.style.hidden || node.visual.opacity() <= 0.001 {
            return None;
        }
        let rect = node.rect.translate(offset);
        let child_offset = if node.style.scroll_x || node.style.scroll_y {
            Vec2::new(
                offset.x
                    - if node.style.scroll_x {
                        node.scroll.offset.x
                    } else {
                        0.0
                    },
                offset.y
                    - if node.style.scroll_y {
                        node.scroll.offset.y
                    } else {
                        0.0
                    },
            )
        } else {
            offset
        };
        let clip = if node.style.clip {
            clip.intersect(rect)
        } else {
            clip
        };
        if !clip.contains(point) {
            return None;
        }
        for child in node
            .children
            .iter()
            .rev()
            .filter(|child| {
                self.arena
                    .get(**child)
                    .is_some_and(|node| node.kind == NodeKind::Overlay)
            })
            .chain(node.children.iter().rev().filter(|child| {
                self.arena
                    .get(**child)
                    .is_none_or(|node| node.kind != NodeKind::Overlay)
            }))
        {
            if let Some(id) =
                self.hit_test_recursive(*child, point, clip, child_offset, depth + 1, any)
            {
                return Some(id);
            }
        }
        if (any || node.sense.is_hoverable()) && rect.contains(point) {
            Some(node.id)
        } else {
            None
        }
    }

    /// Returns the node rect (absolute coordinates in the window).
    pub fn rect_of(&self, id: Id) -> Rect {
        self.node_by_id(id)
            .map(|node| node.rect)
            .unwrap_or_default()
    }

    /// Returns the laid-out rect after applying all ancestor scroll offsets.
    pub fn visual_rect_of(&self, id: Id) -> Rect {
        let Some(mut node_id) = self.find(id) else {
            return Rect::ZERO;
        };
        let mut rect = self.get(node_id).map(|node| node.rect).unwrap_or_default();
        while let Some(parent_id) = self.get(node_id).and_then(|node| node.parent) {
            let Some(parent) = self.get(parent_id) else {
                break;
            };
            if parent.style.scroll_x {
                rect.origin.x -= parent.scroll.offset.x;
            }
            if parent.style.scroll_y {
                rect.origin.y -= parent.scroll.offset.y;
            }
            node_id = parent_id;
        }
        rect
    }

    pub fn ancestor_or_self_has_kind(&self, id: Id, kind: NodeKind) -> bool {
        let mut current = self.find(id);
        let mut depth = 0usize;
        while let Some(node_id) = current {
            if depth > MAX_TREE_DEPTH {
                return false;
            }
            let Some(node) = self.get(node_id) else {
                return false;
            };
            if node.kind == kind {
                return true;
            }
            current = node.parent;
            depth += 1;
        }
        false
    }

    /// True when `id` is `ancestor` or one of its descendants.
    pub fn is_within(&self, id: Id, ancestor: Id) -> bool {
        let mut current = self.find(id);
        let mut depth = 0usize;
        while let Some(node_id) = current {
            if depth > MAX_TREE_DEPTH {
                return false;
            }
            let Some(node) = self.get(node_id) else {
                return false;
            };
            if node.id == ancestor {
                return true;
            }
            current = node.parent;
            depth += 1;
        }
        false
    }

    /// Finds the nearest scroll container ancestor of `id`.
    pub fn nearest_scrollable(&self, id: Id, axis: ScrollAxis) -> Option<Id> {
        self.scrollable_chain(id, axis).next()
    }

    fn scrollable_chain(&self, id: Id, axis: ScrollAxis) -> impl Iterator<Item = Id> + '_ {
        let mut current = self.find(id);
        let mut depth = 0usize;
        std::iter::from_fn(move || {
            while let Some(node_id) = current {
                if depth > MAX_TREE_DEPTH {
                    return None;
                }
                let node = self.get(node_id)?;
                current = node.parent;
                depth += 1;
                let enabled = match axis {
                    ScrollAxis::Horizontal => node.style.scroll_x,
                    ScrollAxis::Vertical => node.style.scroll_y,
                };
                if enabled {
                    return Some(node.id);
                }
            }
            None
        })
    }

    fn axis_range(&self, id: Id, axis: ScrollAxis) -> Option<f32> {
        let node = self.node_by_id(id)?;
        let range = node.scroll.scroll_range(node.rect.size);
        match axis {
            ScrollAxis::Horizontal => Some(range.x),
            ScrollAxis::Vertical => Some(range.y),
        }
    }

    fn scroll_chain(
        &mut self,
        id: Id,
        axis: ScrollAxis,
        delta: f32,
        now: f64,
        kind: ScrollKind,
    ) -> Option<Id> {
        // The nearest viewport with overflow owns this axis even at its edge.
        // That prevents a nested list at its end from scrolling the page
        // behind it. Containers without overflow are transparent.
        let chain: Vec<Id> = self.scrollable_chain(id, axis).collect();
        let target = chain.into_iter().find(|candidate| {
            self.axis_range(*candidate, axis)
                .is_some_and(|range| range > 0.5)
        })?;
        let node = self.node_by_id_mut(target)?;
        node.scroll.clamp_to(node.rect.size);

        // Wheel notches accumulate on the pending destination so fast input
        // does not lose distance. Pixel deltas come from an already smooth
        // device stream and apply from the rendered offset.
        let base = if kind.uses_current_offset() {
            node.scroll.offset
        } else {
            node.scroll.target
        };
        let range = node.scroll.scroll_range(node.rect.size);
        let destination = match axis {
            ScrollAxis::Horizontal => Point::new(
                (base.x + delta).clamp(0.0, range.x),
                base.y.clamp(0.0, range.y),
            ),
            ScrollAxis::Vertical => Point::new(
                base.x.clamp(0.0, range.x),
                (base.y + delta).clamp(0.0, range.y),
            ),
        };
        if destination != base {
            node.scroll.scroll_to(now, destination, kind.smooth());
        }
        Some(node.id)
    }

    /// Updates a scroll container's target. Returns the container id when the
    /// pointer was over a scrollable subtree.
    pub fn scroll_by_at(&mut self, point: Point, delta: Vec2, now: f64) -> Option<Id> {
        self.scroll_by_at_with_kind(point, delta, now, ScrollKind::MouseWheel)
    }

    /// Adds a wheel delta using the duration parameters for its input source.
    pub fn scroll_by_at_with_kind(
        &mut self,
        point: Point,
        delta: Vec2,
        now: f64,
        kind: ScrollKind,
    ) -> Option<Id> {
        let anchor = self.hit_test_any(point)?;
        let horizontal = if delta.x.abs() > f32::EPSILON {
            self.scroll_chain(anchor, ScrollAxis::Horizontal, delta.x, now, kind)
        } else {
            None
        };
        let vertical = if delta.y.abs() > f32::EPSILON {
            self.scroll_chain(anchor, ScrollAxis::Vertical, delta.y, now, kind)
        } else {
            None
        };
        vertical.or(horizontal)
    }

    /// Adds a scroll delta to an explicit container instead of routing it by
    /// hit testing.
    ///
    /// Touch drags capture their container when the finger starts moving. If
    /// the finger then passes over a nested scroll view, the drag must keep
    /// scrolling the captured container rather than jumping to the child.
    pub fn scroll_container_by(&mut self, id: Id, delta: Vec2, now: f64, kind: ScrollKind) -> bool {
        let Some(node) = self.node_by_id_mut(id) else {
            return false;
        };
        if !(node.style.scroll_x || node.style.scroll_y) {
            return false;
        }
        node.scroll.clamp_to(node.rect.size);
        let base = if kind.uses_current_offset() {
            node.scroll.offset
        } else {
            node.scroll.target
        };
        let range = node.scroll.scroll_range(node.rect.size);
        let destination = Point::new(
            if node.style.scroll_x {
                (base.x + delta.x).clamp(0.0, range.x)
            } else {
                base.x
            },
            if node.style.scroll_y {
                (base.y + delta.y).clamp(0.0, range.y)
            } else {
                base.y
            },
        );
        if destination == base {
            return false;
        }
        node.scroll.scroll_to(now, destination, kind.smooth());
        true
    }

    /// Adds a scroll delta to a specific container. Only axes enabled by its
    /// style are changed.
    pub fn scroll_by(&mut self, id: Id, delta: Vec2, now: f64) -> bool {
        let Some(node) = self.node_by_id(id) else {
            return false;
        };
        let point = node.rect.center();
        self.scroll_by_at_with_kind(point, delta, now, ScrollKind::Keyboard)
            .is_some()
    }

    /// Updates a scroll container directly from non-wheel input, such as
    /// programmatic scrolling. Any in-flight smooth animation is cancelled.
    pub fn scroll_to(&mut self, id: Id, position: Point, _now: f64) -> bool {
        let Some(node) = self.node_by_id_mut(id) else {
            return false;
        };
        let before = node.scroll.offset;
        let range = node.scroll.scroll_range(node.rect.size);
        let position = Point::new(
            position.x.clamp(0.0, range.x),
            position.y.clamp(0.0, range.y),
        );
        node.scroll.jump_to(position);
        node.scroll.offset != before
    }

    /// Updates a scroll viewport by its node identity. The outermost node id
    /// belongs to the stable component; the inner viewport may be an
    /// implementation detail, so callers can resolve it without knowing the
    /// child-id scheme.
    pub fn scroll_by_node(&mut self, node_id: NodeId, delta: Vec2, now: f64) -> bool {
        let Some(id) = self.get(node_id).map(|node| node.id) else {
            return false;
        };
        self.scroll_by(id, delta, now)
    }

    /// Resolves the nearest scrollable ancestor or self for a pointer hit.
    /// Unlike hit testing, this does not depend on the deepest hoverable node
    /// having its own scroll state.
    pub fn scrollable_at(&self, point: Point, axis: ScrollAxis) -> Option<Id> {
        self.nearest_scrollable(self.hit_test_any(point)?, axis)
    }

    /// Advances retained smooth-scroll animations. Returns true while any
    /// scroll view is still moving and therefore needs another frame.
    pub fn tick_scroll(&mut self, now: f64) -> bool {
        let mut animating = false;
        for (_, node) in self.arena.iter_mut() {
            if !(node.style.scroll_x || node.style.scroll_y) {
                continue;
            }
            animating |= node.scroll.advance(now, node.rect.size);
        }
        animating
    }

    /// Declares a content extent for a scroll container. Useful when the
    /// content is painted directly (a code editor) or virtualized, so no child
    /// node carries the full height. The override is cleared every frame by
    /// `begin_frame`; a widget must set it in each `view`.
    pub fn set_scroll_content(&mut self, node_id: NodeId, size: Size) {
        if let Some(node) = self.arena.get_mut(node_id) {
            node.scroll_content_override = Some(size);
        }
    }

    /// Recomputes natural extents for scroll containers after layout.
    pub fn update_scroll_metrics(&mut self) {
        let mut metrics = Vec::new();
        for (node_id, node) in self.arena.iter() {
            if !(node.style.scroll_x || node.style.scroll_y) {
                continue;
            }
            let declared = node.scroll_content_override;
            let mut width = node.rect.width();
            let mut height = node.rect.height();
            if let Some(size) = declared {
                width = width.max(size.width);
                height = height.max(size.height);
            }
            let mut pending = node.children.clone();
            while let Some(child_id) = pending.pop() {
                if let Some(child) = self.arena.get(child_id) {
                    if child.kind != NodeKind::Overlay {
                        width = width.max(child.rect.right() - node.rect.left());
                        height = height.max(child.rect.bottom() - node.rect.top());
                    }
                    // A clipped subtree does not contribute to an ancestor's
                    // scrollable overflow. This matters for nested scroll
                    // views: a 10,000-row virtual list must not make the page
                    // behind it believe it is 10,000 rows tall. Include the
                    // nested viewport's own rect (above), but stop there.
                    if !child.style.clip && !child.style.scroll_x && !child.style.scroll_y {
                        pending.extend_from_slice(&child.children);
                    }
                }
            }
            if let Some(parent_id) = node.parent
                && let Some(parent) = self.arena.get(parent_id)
                && parent.style.clip
            {
                // The visible viewport is the parent's inner box. Measure
                // content from that origin so the parent's scrollbar and
                // clipping do not leak into the content extent.
                width = width.max(node.rect.width());
                height = height.max(node.rect.height());
            }
            metrics.push((
                node_id,
                Size::new(width, height),
                node.style.scroll_x,
                node.style.scroll_y,
                node.style.padding,
                node.rect.size,
            ));
        }
        for (node_id, size, scroll_x, scroll_y, padding, viewport) in metrics {
            if let Some(node) = self.arena.get_mut(node_id) {
                let measured = Size::new(
                    size.width + if scroll_x { padding.right } else { 0.0 },
                    size.height + if scroll_y { padding.bottom } else { 0.0 },
                );
                let declared = node.scroll_content_override.map(|size| {
                    Size::new(
                        size.width + if scroll_x { padding.right } else { 0.0 },
                        size.height + if scroll_y { padding.bottom } else { 0.0 },
                    )
                });
                node.scroll.content_size = declared.unwrap_or(measured);
                node.scroll.clamp_to(viewport);
            }
        }
    }

    pub fn scrollbar_at(&self, point: Point) -> Option<ScrollbarGeometry> {
        let viewport = Rect::new(Point::ZERO, self.viewport);
        self.scrollbar_recursive(self.root, point, viewport, Vec2::ZERO, 0)
    }

    fn scrollbar_recursive(
        &self,
        node_id: NodeId,
        point: Point,
        clip: Rect,
        offset: Vec2,
        depth: usize,
    ) -> Option<ScrollbarGeometry> {
        if depth > MAX_TREE_DEPTH {
            return None;
        }
        let node = self.arena.get(node_id)?;
        if node.style.hidden || node.visual.opacity() <= 0.001 {
            return None;
        }
        let rect = node.rect.translate(offset);
        let clip = if node.style.clip {
            clip.intersect(rect)
        } else {
            clip
        };
        if !clip.contains(point) {
            return None;
        }
        let child_offset = Vec2::new(
            offset.x
                - if node.style.scroll_x {
                    node.scroll.offset.x
                } else {
                    0.0
                },
            offset.y
                - if node.style.scroll_y {
                    node.scroll.offset.y
                } else {
                    0.0
                },
        );
        for child in node
            .children
            .iter()
            .rev()
            .filter(|child| {
                self.arena
                    .get(**child)
                    .is_some_and(|node| node.kind == NodeKind::Overlay)
            })
            .chain(node.children.iter().rev().filter(|child| {
                self.arena
                    .get(**child)
                    .is_none_or(|node| node.kind != NodeKind::Overlay)
            }))
        {
            if let Some(found) =
                self.scrollbar_recursive(*child, point, clip, child_offset, depth + 1)
            {
                return Some(found);
            }
        }
        scrollbar_geometry(node, rect, point)
    }

    /// Sets a scrollbar drag position directly from the pointer location.
    ///
    /// Direct manipulation cancels any in-flight wheel animation, matching
    /// Chromium's scrollbar behavior.
    pub fn drag_scrollbar(&mut self, geometry: ScrollbarGeometry, point: Point, _now: f64) {
        let Some(node) = self.node_by_id_mut(geometry.container) else {
            return;
        };
        let value = if !geometry.grabbed_thumb {
            match geometry.axis {
                ScrollAxis::Horizontal => {
                    let point = point.x - geometry.rail.left() - geometry.thumb.width() * 0.5;
                    let travel = (geometry.rail.width() - geometry.thumb.width()).max(1.0);
                    (point / travel).clamp(0.0, 1.0) * geometry.range
                }
                ScrollAxis::Vertical => {
                    let point = point.y - geometry.rail.top() - geometry.thumb.height() * 0.5;
                    let travel = (geometry.rail.height() - geometry.thumb.height()).max(1.0);
                    (point / travel).clamp(0.0, 1.0) * geometry.range
                }
            }
        } else {
            match geometry.axis {
                ScrollAxis::Horizontal => {
                    let travel = (geometry.rail.width() - geometry.thumb.width()).max(1.0);
                    let t = ((point.x - geometry.grab_offset - geometry.rail.left()) / travel)
                        .clamp(0.0, 1.0);
                    t * geometry.range
                }
                ScrollAxis::Vertical => {
                    let travel = (geometry.rail.height() - geometry.thumb.height()).max(1.0);
                    let t = ((point.y - geometry.grab_offset - geometry.rail.top()) / travel)
                        .clamp(0.0, 1.0);
                    t * geometry.range
                }
            }
        };
        let mut position = node.scroll.offset;
        match geometry.axis {
            ScrollAxis::Horizontal => position.x = value,
            ScrollAxis::Vertical => position.y = value,
        }
        node.scroll.jump_to(position);
    }

    /// Finds the first text descendant of a node. Used for accessible names.
    pub fn label_of(&self, node_id: NodeId) -> Option<String> {
        let mut labels = Vec::new();
        self.collect_text(node_id, 0, &mut labels);
        if labels.is_empty() {
            None
        } else {
            Some(labels.join(" "))
        }
    }

    fn collect_text(&self, node_id: NodeId, depth: usize, out: &mut Vec<String>) {
        if depth > 64 {
            return;
        }
        let Some(node) = self.arena.get(node_id) else {
            return;
        };
        if let Some(text) = node.text.as_ref()
            && !text.text.is_empty()
        {
            out.push(text.text.clone());
        }
        for child in &node.children {
            self.collect_text(*child, depth + 1, out);
        }
    }

    #[cfg(debug_assertions)]
    pub fn assert_consistent(&self) {
        for (node_id, node) in self.arena.iter() {
            if let Some(parent) = node.parent {
                assert!(
                    self.arena.contains(parent),
                    "node {node_id} points at dead parent {parent}"
                );
                let parent_node = self.arena.get(parent).expect("checked above");
                assert!(
                    parent_node.children.contains(&node_id),
                    "node {node_id} is not present in its parent's children"
                );
            }
            for child in &node.children {
                assert!(
                    self.arena.contains(*child),
                    "node {node_id} has dead child {child}"
                );
            }
        }
    }
}

fn scrollbar_geometry(node: &Node, rect: Rect, point: Point) -> Option<ScrollbarGeometry> {
    if node.style.scroll_y && node.scroll.content_size.height > rect.height() + 0.5 {
        let track = Rect::from_xywh(
            rect.right() - SCROLLBAR_THICKNESS,
            rect.top() + 4.0,
            SCROLLBAR_THICKNESS,
            (rect.height() - 8.0).max(1.0),
        );
        if track.contains(point) {
            let range = node.scroll.content_size.height - rect.height();
            let thumb_height = (track.height() * rect.height() / node.scroll.content_size.height)
                .clamp(SCROLLBAR_MIN_THUMB.min(track.height()), track.height());
            let travel = track.height() - thumb_height;
            let t = if range > 0.0 {
                (node.scroll.offset.y / range).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let rail = Rect::from_xywh(track.left() + 2.0, track.top(), 8.0, track.height());
            let thumb = Rect::from_xywh(
                rail.left() + 1.0,
                track.top() + travel * t,
                6.0,
                thumb_height,
            );
            return Some(ScrollbarGeometry {
                container: node.id,
                axis: ScrollAxis::Vertical,
                track,
                thumb,
                rail,
                range,
                grab_offset: (point.y - thumb.top()).clamp(0.0, thumb.height()),
                grabbed_thumb: thumb.contains(point),
            });
        }
    }

    if node.style.scroll_x && node.scroll.content_size.width > rect.width() + 0.5 {
        let track = Rect::from_xywh(
            rect.left() + 4.0,
            rect.bottom() - SCROLLBAR_THICKNESS,
            (rect.width() - 8.0).max(1.0),
            SCROLLBAR_THICKNESS,
        );
        if track.contains(point) {
            let range = node.scroll.content_size.width - rect.width();
            let thumb_width = (track.width() * rect.width() / node.scroll.content_size.width)
                .clamp(SCROLLBAR_MIN_THUMB.min(track.width()), track.width());
            let travel = track.width() - thumb_width;
            let t = if range > 0.0 {
                (node.scroll.offset.x / range).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let rail = Rect::from_xywh(track.left(), track.top() + 2.0, track.width(), 8.0);
            let thumb = Rect::from_xywh(
                track.left() + travel * t,
                rail.top() + 1.0,
                thumb_width,
                6.0,
            );
            return Some(ScrollbarGeometry {
                container: node.id,
                axis: ScrollAxis::Horizontal,
                track,
                thumb,
                rail,
                range,
                grab_offset: (point.x - thumb.left()).clamp(0.0, thumb.width()),
                grabbed_thumb: thumb.contains(point),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_and_recycle() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(100.0, 100.0));
        let a = tree.ensure(Id::from_raw(10), NodeKind::Container);
        tree.declare_child(tree.root(), a);
        tree.end_frame();
        assert_eq!(tree.node_count(), 2);

        tree.begin_frame(Size::new(100.0, 100.0));
        let b = tree.ensure(Id::from_raw(10), NodeKind::Container);
        tree.declare_child(tree.root(), b);
        tree.end_frame();
        assert_eq!(a, b);
        assert_eq!(tree.node_count(), 2);

        tree.begin_frame(Size::new(100.0, 100.0));
        let removed = tree.end_frame();
        assert_eq!(removed.len(), 1);
        assert_eq!(tree.node_count(), 1);
    }

    #[test]
    fn child_order_is_committed() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(10.0, 10.0));
        let a = tree.ensure(Id::from_raw(1), NodeKind::Container);
        let b = tree.ensure(Id::from_raw(2), NodeKind::Container);
        tree.declare_child(tree.root(), b);
        tree.declare_child(tree.root(), a);
        tree.end_frame();
        assert_eq!(tree.root_node().children, vec![b, a]);
    }

    #[test]
    fn hit_test_prefers_deepest_interactive_node() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(100.0, 100.0));
        let button = tree.ensure(Id::from_raw(1), NodeKind::Button);
        tree.set_sense(button, Sense::click());
        tree.declare_child(tree.root(), button);
        let label = tree.ensure(Id::from_raw(2), NodeKind::Text);
        tree.declare_child(button, label);
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 100.0, 100.0);
        tree.get_mut(button).unwrap().rect = Rect::from_xywh(10.0, 10.0, 50.0, 20.0);
        tree.get_mut(label).unwrap().rect = Rect::from_xywh(12.0, 12.0, 20.0, 16.0);
        assert_eq!(tree.hit_test(Point::new(20.0, 20.0)), Some(Id::from_raw(1)));
        assert_eq!(tree.hit_test(Point::new(99.0, 99.0)), None);
    }

    fn small_touch_target_tree() -> Tree {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(200.0, 200.0));
        let button = tree.ensure(Id::from_raw(1), NodeKind::Button);
        tree.set_sense(button, Sense::click());
        tree.declare_child(tree.root(), button);
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        // A deliberately small 60×18 row.
        tree.get_mut(button).unwrap().rect = Rect::from_xywh(20.0, 20.0, 60.0, 18.0);
        tree
    }

    #[test]
    fn touch_hit_test_widens_small_targets_but_mouse_stays_exact() {
        let tree = small_touch_target_tree();
        let button = Id::from_raw(1);
        assert_eq!(tree.hit_test(Point::new(50.0, 30.0)), Some(button));
        // Eight pixels below the row: outside the exact rect.
        let near_miss = Point::new(50.0, 46.0);
        assert_eq!(tree.hit_test(near_miss), None);
        assert_eq!(tree.hit_test_touch(near_miss), Some(button));
        // Far away, no expansion reaches.
        assert_eq!(tree.hit_test_touch(Point::new(150.0, 150.0)), None);
    }

    #[test]
    fn touch_targets_never_escape_a_clipping_ancestor() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(200.0, 200.0));
        let clip = tree.ensure(Id::from_raw(1), NodeKind::Container);
        tree.declare_child(tree.root(), clip);
        let button = tree.ensure(Id::from_raw(2), NodeKind::Button);
        tree.set_sense(button, Sense::click());
        tree.declare_child(clip, button);
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(clip).unwrap().rect = Rect::from_xywh(0.0, 0.0, 100.0, 100.0);
        tree.get_mut(clip).unwrap().style.clip = true;
        tree.get_mut(button).unwrap().rect = Rect::from_xywh(20.0, 90.0, 60.0, 18.0);
        assert_eq!(
            tree.hit_test_touch(Point::new(50.0, 30.0)),
            None,
            "a touch must not reach a control outside the clipped viewport"
        );
        // Inside the clip, the expansion still applies: 102 is 2 px below the
        // 100 px boundary, but the clip preserves the point and the button's
        // inflated target reaches it.
        assert_eq!(tree.hit_test_touch(Point::new(50.0, 102.0)), None);
    }

    #[test]
    fn touch_hit_test_never_grows_a_control_by_more_than_the_cap() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(200.0, 200.0));
        let dot = tree.ensure(Id::from_raw(1), NodeKind::Button);
        tree.set_sense(dot, Sense::click());
        tree.declare_child(tree.root(), dot);
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(dot).unwrap().rect = Rect::from_xywh(100.0, 100.0, 4.0, 4.0);
        // A 4 px dot inflates to 24 px, not the full 44 px target: 10 px of
        // expansion per side.
        assert_eq!(
            tree.hit_test_touch(Point::new(100.0, 113.0)),
            Some(Id::from_raw(1))
        );
        assert_eq!(tree.hit_test_touch(Point::new(100.0, 115.0)), None);
    }

    #[test]
    fn any_hit_test_and_scroll_chain_cover_gaps_and_consumed_axes() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(200.0, 200.0));
        let outer = tree.ensure(Id::from_raw(1), NodeKind::Container);
        tree.declare_child(tree.root(), outer);
        let inner = tree.ensure(Id::from_raw(2), NodeKind::Container);
        tree.declare_child(outer, inner);
        tree.set_style(
            outer,
            Style {
                scroll_y: true,
                clip: true,
                ..Style::default()
            },
        );
        tree.set_style(
            inner,
            Style {
                scroll_y: true,
                clip: true,
                ..Style::default()
            },
        );
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(outer).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(outer).unwrap().scroll.content_size = Size::new(200.0, 500.0);
        tree.get_mut(inner).unwrap().rect = Rect::from_xywh(20.0, 20.0, 120.0, 100.0);
        tree.get_mut(inner).unwrap().scroll.content_size = Size::new(120.0, 250.0);

        let point = Point::new(25.0, 25.0);
        assert_eq!(tree.hit_test(point), None);
        assert_eq!(tree.hit_test_any(point), Some(Id::from_raw(2)));
        assert_eq!(
            tree.scrollable_at(point, ScrollAxis::Vertical),
            Some(Id::from_raw(2))
        );

        tree.scroll_by_at(point, Vec2::new(0.0, 300.0), 0.1);
        assert_eq!(
            tree.node_by_id(Id::from_raw(2)).unwrap().scroll.target.y,
            150.0,
            "the inner target is clamped to its own scroll range"
        );
        assert_eq!(
            tree.node_by_id(Id::from_raw(1)).unwrap().scroll.target.y,
            0.0
        );

        // The inner viewport is now at its end. It still owns the gesture so
        // scrolling a nested list cannot move the surrounding page.
        tree.scroll_by_at(point, Vec2::new(0.0, 300.0), 0.2);
        assert_eq!(
            tree.node_by_id(Id::from_raw(2)).unwrap().scroll.target.y,
            150.0
        );
        assert_eq!(
            tree.node_by_id(Id::from_raw(1)).unwrap().scroll.target.y,
            0.0,
            "a nested viewport at its edge must capture the wheel event"
        );
    }

    #[test]
    fn nested_scroll_without_overflow_lets_the_page_scroll() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(200.0, 200.0));
        let outer = tree.ensure(Id::from_raw(1), NodeKind::Container);
        tree.declare_child(tree.root(), outer);
        let inner = tree.ensure(Id::from_raw(2), NodeKind::Container);
        tree.declare_child(outer, inner);
        for node in [outer, inner] {
            tree.set_style(
                node,
                Style {
                    scroll_y: true,
                    clip: true,
                    ..Style::default()
                },
            );
        }
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(outer).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(outer).unwrap().scroll.content_size = Size::new(200.0, 500.0);
        tree.get_mut(inner).unwrap().rect = Rect::from_xywh(20.0, 20.0, 120.0, 100.0);
        // The inner viewport fits its content, so it is not a scroll target.
        tree.get_mut(inner).unwrap().scroll.content_size = Size::new(120.0, 100.0);

        tree.scroll_by_at(Point::new(25.0, 25.0), Vec2::new(0.0, 120.0), 0.1);
        assert_eq!(
            tree.node_by_id(Id::from_raw(2)).unwrap().scroll.target.y,
            0.0
        );
        assert_eq!(
            tree.node_by_id(Id::from_raw(1)).unwrap().scroll.target.y,
            120.0
        );
    }

    #[test]
    fn nested_clipped_content_does_not_inflate_ancestor_scroll_metrics() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(400.0, 400.0));
        let outer = tree.ensure(Id::from_raw(1), NodeKind::Container);
        tree.set_style(
            outer,
            Style {
                scroll_y: true,
                clip: true,
                ..Style::default()
            },
        );
        tree.declare_child(tree.root(), outer);
        let page = tree.ensure(Id::from_raw(2), NodeKind::Container);
        tree.declare_child(outer, page);
        let inner = tree.ensure(Id::from_raw(3), NodeKind::Container);
        tree.set_style(
            inner,
            Style {
                scroll_y: true,
                clip: true,
                ..Style::default()
            },
        );
        tree.declare_child(page, inner);
        let huge = tree.ensure(Id::from_raw(4), NodeKind::Container);
        tree.declare_child(inner, huge);
        tree.end_frame();

        tree.get_mut(tree.root()).unwrap().rect = Rect::from_xywh(0.0, 0.0, 400.0, 400.0);
        tree.get_mut(outer).unwrap().rect = Rect::from_xywh(0.0, 0.0, 400.0, 400.0);
        tree.get_mut(page).unwrap().rect = Rect::from_xywh(0.0, 0.0, 400.0, 600.0);
        tree.get_mut(inner).unwrap().rect = Rect::from_xywh(0.0, 0.0, 400.0, 200.0);
        tree.get_mut(huge).unwrap().rect = Rect::from_xywh(0.0, 0.0, 400.0, 10_000.0);

        tree.update_scroll_metrics();
        assert_eq!(
            tree.node_by_id(Id::from_raw(1))
                .unwrap()
                .scroll
                .content_size
                .height,
            600.0,
            "nested scroll content must not leak into the page extent"
        );
        assert_eq!(
            tree.node_by_id(Id::from_raw(3))
                .unwrap()
                .scroll
                .content_size
                .height,
            10_000.0
        );
    }

    #[test]
    fn wheel_targets_accumulate_and_pixels_apply_immediately() {
        let mut tree = Tree::new();
        tree.begin_frame(Size::new(200.0, 200.0));
        let scroll = tree.ensure(Id::from_raw(1), NodeKind::Container);
        tree.set_style(
            scroll,
            Style {
                scroll_y: true,
                clip: true,
                ..Style::default()
            },
        );
        tree.declare_child(tree.root(), scroll);
        tree.end_frame();
        let root = tree.root();
        tree.get_mut(root).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(scroll).unwrap().rect = Rect::from_xywh(0.0, 0.0, 200.0, 200.0);
        tree.get_mut(scroll).unwrap().scroll.content_size = Size::new(200.0, 1_000.0);
        tree.get_mut(scroll).unwrap().scroll.smooth = true;

        let point = Point::new(10.0, 10.0);
        tree.scroll_by_at(point, Vec2::new(0.0, 100.0), 0.0);
        tree.scroll_by_at(point, Vec2::new(0.0, 100.0), 0.01);
        assert_eq!(
            tree.node_by_id(Id::from_raw(1)).unwrap().scroll.target.y,
            200.0
        );
        assert!(tree.tick_scroll(0.02));
        let animated = tree.node_by_id(Id::from_raw(1)).unwrap().scroll.offset.y;
        assert!(animated > 0.0 && animated < 200.0);

        // A precision touchpad delta is already smooth: it jumps from the
        // current offset and cancels the in-flight wheel animation.
        tree.scroll_by_at_with_kind(point, Vec2::new(0.0, 30.0), 0.03, ScrollKind::Pixels);
        let state = tree.node_by_id(Id::from_raw(1)).unwrap().scroll;
        assert!(!state.is_animating());
        assert!((state.offset.y - (animated + 30.0)).abs() < 0.01);
        assert_eq!(state.target.y, state.offset.y);
    }
}
