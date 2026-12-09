//! Touch recognition state.
//!
//! The backend forwards raw [`InputEvent::Touch`](kasumi_core::InputEvent)
//! events. This module keeps the retained bookkeeping the runtime needs to turn
//! them into ordinary pointer interaction plus gestures: which fingers are
//! down, how far they travelled, the recent samples used to estimate a fling
//! velocity, and the tap / long-press timers.
//!
//! Tree queries (is the pressed widget a drag target, which scroll view is
//! under the finger) stay in the runtime. Everything here is pure data and
//! arithmetic so it can be unit tested without a window.

use std::collections::{BTreeMap, VecDeque};

use kasumi_core::{GestureEvent, Point, PointerKind, Vec2};

/// Movement, in logical pixels, that still counts as a tap.
pub(crate) const TAP_SLOP: f32 = 12.0;
/// Movement allowed for the second and third tap of a multi-tap.
pub(crate) const MULTI_TAP_SLOP: f32 = 36.0;
/// Maximum time between taps that form one double or triple tap.
pub(crate) const TAP_WINDOW: f64 = 0.4;
/// How long a finger must rest before a long press is reported.
pub(crate) const LONG_PRESS_DELAY: f64 = 0.5;
/// Movement past which a finger drag is routed to a widget or a scroll view.
pub(crate) const DRAG_SLOP: f32 = 8.0;
/// Time window used to estimate the release velocity of a drag.
pub(crate) const VELOCITY_WINDOW: f64 = 0.1;
/// Minimum release speed, in logical pixels per second, that starts a fling.
pub(crate) const FLING_MIN_SPEED: f32 = 80.0;
/// Upper bound on fling speed so one flick cannot cross a list arbitrarily far.
pub(crate) const FLING_MAX_SPEED: f32 = 6000.0;
/// Exponential velocity decay per second. `e^-4.6` is about 1 %, so a flick
/// glides for roughly a second.
pub(crate) const FLING_DECAY: f32 = 4.6;
/// Speed at which a fling is considered finished.
pub(crate) const FLING_STOP_SPEED: f32 = 40.0;

/// One finger currently on the surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Finger {
    pub start: Point,
    pub position: Point,
    pub started: f64,
    /// Longest distance from `start` seen so far.
    pub travel: f32,
}

impl Finger {
    fn new(position: Point, now: f64) -> Self {
        Self {
            start: position,
            position,
            started: now,
            travel: 0.0,
        }
    }

    fn update(&mut self, position: Point) {
        self.position = position;
        self.travel = self.travel.max((position - self.start).length());
    }
}

/// A completed tap, used to recognize double and triple taps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TapRecord {
    pub time: f64,
    pub position: Point,
    pub count: u8,
}

/// The two-finger gesture in progress.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MultiTouch {
    /// Distance between the fingers at the previous sample.
    previous_distance: f32,
    /// Angle of the finger pair at the previous sample, in radians.
    previous_angle: f32,
    /// Centroid of the pair at the previous sample.
    previous_center: Point,
}

/// What one two-finger sample produced.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MultiStep {
    /// Centroid of the pair at this sample.
    pub center: Point,
    /// Centroid movement since the previous sample, i.e. a two-finger pan.
    pub delta: Vec2,
    /// Magnification or rotation, when the pair changed shape.
    pub gesture: Option<GestureEvent>,
}

impl MultiTouch {
    /// Builds the state for two touches. A degenerate pair (both fingers on
    /// the same pixel) is valid and simply produces no magnification.
    pub(crate) fn new(a: Point, b: Point) -> Self {
        Self {
            previous_distance: (b - a).length(),
            previous_angle: angle(a, b),
            previous_center: Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5),
        }
    }

    /// Updates the pair and reports the incremental pan, magnification or
    /// rotation. Incremental values make playback independent of the frame
    /// rate and let an application accumulate them without absolute anchors.
    pub(crate) fn update(&mut self, a: Point, b: Point) -> MultiStep {
        let center = Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
        let delta = Vec2::new(
            center.x - self.previous_center.x,
            center.y - self.previous_center.y,
        );
        self.previous_center = center;
        let distance = (b - a).length();
        let angle = angle(a, b);
        let scale = if self.previous_distance > 1.0 && distance > 1.0 {
            distance / self.previous_distance
        } else {
            1.0
        };
        let mut rotation = angle - self.previous_angle;
        // Unwrap across the ±π seam so a rotation past 180° stays continuous.
        while rotation > std::f32::consts::PI {
            rotation -= std::f32::consts::TAU;
        }
        while rotation < -std::f32::consts::PI {
            rotation += std::f32::consts::TAU;
        }
        self.previous_distance = distance;
        self.previous_angle = angle;

        let gesture = if (scale - 1.0).abs() > 0.002 {
            Some(GestureEvent::Pinch { center, scale })
        } else if rotation.abs() > 0.002 {
            Some(GestureEvent::Rotate {
                center,
                delta: rotation,
            })
        } else {
            None
        };
        MultiStep {
            center,
            delta,
            gesture,
        }
    }
}

/// A flick in progress: a velocity that decays every frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fling {
    pub velocity: Vec2,
}

impl Fling {
    /// Advances the fling by `dt` seconds and returns the scroll delta for this
    /// frame, or `None` once it has come to rest.
    pub(crate) fn step(&mut self, dt: f64) -> Option<Vec2> {
        if dt <= 0.0 {
            return None;
        }
        let speed = self.velocity.length();
        if speed < FLING_STOP_SPEED {
            return None;
        }
        let dt = dt as f32;
        let delta = Vec2::new(self.velocity.x * dt, self.velocity.y * dt);
        let decay = (-FLING_DECAY * dt).exp();
        self.velocity = Vec2::new(self.velocity.x * decay, self.velocity.y * decay);
        Some(delta)
    }
}

/// Retained touch interaction state for one window.
#[derive(Debug)]
pub(crate) struct TouchState {
    /// Every finger currently on the surface, ordered by id for stable
    /// two-finger geometry.
    pub fingers: BTreeMap<u64, Finger>,
    /// Device that most recently drove the pointer. A touch device has no
    /// hover, so the runtime keeps this across frames to suppress hover
    /// highlighting after the finger lifts.
    pub last_pointer: PointerKind,
    /// The finger that owns the synthetic pointer.
    pub primary: Option<u64>,
    /// The synthetic pointer press is currently delivered to widgets.
    pub pressing: bool,
    /// The press was claimed by a widget that handles drags itself (slider,
    /// text selection, splitter); it must not turn into a scroll.
    pub widget_drag: bool,
    /// Requested scroll container for a two-finger drag. Two-finger panning has
    /// no single finger to hit test, so it scrolls the container that was under
    /// the first finger.
    pub pan_anchor: Option<kasumi_core::Id>,
    /// The press turned into a scroll; the press must not click on release.
    pub scrolling: bool,
    /// A long press has been reported for this touch sequence.
    pub long_pressed: bool,
    /// A second finger joined the sequence. Such a sequence can pan, pinch or
    /// rotate, but it must not click or fling: the user is manipulating the
    /// view, not throwing it.
    pub saw_multi: bool,
    /// Recent primary-finger samples used for the release velocity.
    pub samples: VecDeque<(f64, Point)>,
    /// Last completed tap, for double and triple tap counting.
    pub last_tap: Option<TapRecord>,
    /// The two-finger gesture in progress.
    pub multi: Option<MultiTouch>,
    /// A fling still moving the scroll view.
    pub fling: Option<Fling>,
    /// Scroll container that owns the drag or the fling.
    pub scroll_anchor: Option<kasumi_core::Id>,
    /// Deadline for the long-press timer, in input time.
    pub long_press_at: Option<f64>,
}

impl Default for TouchState {
    fn default() -> Self {
        Self {
            last_pointer: PointerKind::Mouse,
            fingers: BTreeMap::new(),
            primary: None,
            pressing: false,
            widget_drag: false,
            scrolling: false,
            long_pressed: false,
            saw_multi: false,
            samples: VecDeque::new(),
            last_tap: None,
            multi: None,
            fling: None,
            scroll_anchor: None,
            pan_anchor: None,
            long_press_at: None,
        }
    }
}

impl TouchState {
    /// True while a finger is down or momentum is still running.
    pub fn is_active(&self) -> bool {
        !self.fingers.is_empty() || self.fling.is_some()
    }

    /// Remaining time before the pending long press fires, in seconds. The
    /// frame loop schedules a wake-up for it instead of spinning.
    pub(crate) fn long_press_remaining(&self, now: f64) -> Option<f64> {
        let at = self.long_press_at?;
        if self.long_pressed || self.scrolling || self.fingers.len() != 1 {
            return None;
        }
        Some((at - now).max(0.0))
    }

    pub(crate) fn finger_count(&self) -> usize {
        self.fingers.len()
    }

    pub(crate) fn start_finger(&mut self, id: u64, position: Point, now: f64) {
        self.fingers.insert(id, Finger::new(position, now));
        if self.primary.is_none() {
            self.primary = Some(id);
            self.samples.clear();
            self.samples.push_back((now, position));
            self.long_press_at = Some(now + LONG_PRESS_DELAY);
        }
    }

    pub(crate) fn update_finger(&mut self, id: u64, position: Point, now: f64) -> Option<Finger> {
        let finger = self.fingers.get_mut(&id)?;
        finger.update(position);
        let finger = *finger;
        if self.primary == Some(id) {
            self.samples.push_back((now, position));
            while self
                .samples
                .front()
                .is_some_and(|(time, _)| now - *time > VELOCITY_WINDOW)
            {
                self.samples.pop_front();
            }
            if finger.travel > DRAG_SLOP {
                self.long_press_at = None;
            }
        }
        Some(finger)
    }

    pub(crate) fn remove_finger(&mut self, id: u64) -> Option<Finger> {
        let finger = self.fingers.remove(&id)?;
        if self.primary == Some(id) {
            self.primary = self.fingers.keys().next().copied();
        }
        if self.fingers.len() < 2 {
            self.multi = None;
        }
        Some(finger)
    }

    /// Velocity of the primary finger over the sampling window, in logical
    /// pixels per second. Returns zero when the samples are too old or too few.
    pub(crate) fn release_velocity(&self, now: f64) -> Vec2 {
        let Some((newest_time, newest)) = self.samples.back() else {
            return Vec2::ZERO;
        };
        if now - *newest_time > VELOCITY_WINDOW {
            return Vec2::ZERO;
        }
        let Some((oldest_time, oldest)) = self.samples.front() else {
            return Vec2::ZERO;
        };
        let elapsed = *newest_time - *oldest_time;
        if elapsed <= 0.001 {
            return Vec2::ZERO;
        }
        let velocity = Vec2::new(
            (newest.x - oldest.x) / elapsed as f32,
            (newest.y - oldest.y) / elapsed as f32,
        );
        let speed = velocity.length();
        if speed <= FLING_MIN_SPEED {
            return Vec2::ZERO;
        }
        let scale = (FLING_MAX_SPEED / speed).min(1.0);
        Vec2::new(velocity.x * scale, velocity.y * scale)
    }

    /// Records a completed tap and returns its count within the tap window.
    pub(crate) fn record_tap(&mut self, position: Point, now: f64) -> u8 {
        let count = match self.last_tap {
            Some(previous)
                if now - previous.time <= TAP_WINDOW
                    && (position - previous.position).length() <= MULTI_TAP_SLOP =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.last_tap = Some(TapRecord {
            time: now,
            position,
            count,
        });
        count
    }

    /// Forgets the tap sequence, e.g. after the finger turned into a scroll.
    pub(crate) fn break_tap_sequence(&mut self) {
        self.last_tap = None;
    }

    /// Ends the current touch interaction without a click.
    ///
    /// `pan_anchor` is deliberately kept: a fling keeps scrolling the captured
    /// container after the finger lifts, and a second finger can still pan the
    /// same view. It is replaced by the next `Started` sample.
    pub(crate) fn reset_sequence(&mut self) {
        self.pressing = false;
        self.widget_drag = false;
        self.scrolling = false;
        self.long_pressed = false;
        self.long_press_at = None;
        self.samples.clear();
        self.scroll_anchor = None;
    }
}

fn angle(a: Point, b: Point) -> f32 {
    (b.y - a.y).atan2(b.x - a.x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_release_does_not_fling() {
        let mut touch = TouchState::default();
        touch.start_finger(1, Point::new(0.0, 0.0), 0.0);
        touch.update_finger(1, Point::new(1.0, 0.0), 0.05);
        assert_eq!(touch.release_velocity(0.05), Vec2::ZERO);
    }

    #[test]
    fn a_fast_release_is_capped() {
        let mut touch = TouchState::default();
        touch.start_finger(1, Point::new(0.0, 0.0), 0.0);
        touch.update_finger(1, Point::new(5000.0, 0.0), 0.01);
        let velocity = touch.release_velocity(0.01);
        assert!(velocity.x > 0.0);
        assert!(velocity.length() <= FLING_MAX_SPEED + 0.01);
    }

    #[test]
    fn stale_samples_do_not_produce_a_fling() {
        let mut touch = TouchState::default();
        touch.start_finger(1, Point::ZERO, 0.0);
        touch.update_finger(1, Point::new(100.0, 0.0), 0.01);
        assert_eq!(touch.release_velocity(1.0), Vec2::ZERO);
    }

    #[test]
    fn taps_within_the_window_count_up_and_wrap() {
        let mut touch = TouchState::default();
        let point = Point::new(10.0, 10.0);
        assert_eq!(touch.record_tap(point, 0.0), 1);
        assert_eq!(touch.record_tap(point, 0.1), 2);
        assert_eq!(touch.record_tap(point, 0.2), 3);
        assert_eq!(touch.record_tap(point, 0.3), 1);
    }

    #[test]
    fn distant_or_late_taps_restart_the_count() {
        let mut touch = TouchState::default();
        assert_eq!(touch.record_tap(Point::ZERO, 0.0), 1);
        assert_eq!(touch.record_tap(Point::new(200.0, 0.0), 0.1), 1);
        assert_eq!(touch.record_tap(Point::new(200.0, 0.0), 1.0), 1);
    }

    #[test]
    fn long_press_is_cancelled_by_a_drag() {
        let mut touch = TouchState::default();
        touch.start_finger(1, Point::ZERO, 0.0);
        assert_eq!(touch.long_press_at, Some(LONG_PRESS_DELAY));
        touch.update_finger(1, Point::new(20.0, 0.0), 0.1);
        assert_eq!(touch.long_press_at, None);
    }

    #[test]
    fn pinch_reports_incremental_scale() {
        let mut multi = MultiTouch::new(Point::new(0.0, 0.0), Point::new(100.0, 0.0));
        let step = multi.update(Point::new(0.0, 0.0), Point::new(200.0, 0.0));
        match step.gesture {
            Some(GestureEvent::Pinch { scale, center }) => {
                assert!((scale - 2.0).abs() < 0.001, "scale was {scale}");
                assert_eq!(center, Point::new(100.0, 0.0));
            }
            other => panic!("expected a pinch, got {other:?}"),
        }
    }

    #[test]
    fn rotation_is_reported_when_the_distance_is_unchanged() {
        let mut multi = MultiTouch::new(Point::new(0.0, 0.0), Point::new(100.0, 0.0));
        let step = multi.update(Point::new(50.0, -50.0), Point::new(50.0, 50.0));
        assert!(matches!(step.gesture, Some(GestureEvent::Rotate { .. })));
    }

    #[test]
    fn two_finger_pan_reports_the_centroid_delta() {
        let mut multi = MultiTouch::new(Point::new(0.0, 0.0), Point::new(100.0, 0.0));
        let step = multi.update(Point::new(0.0, 30.0), Point::new(100.0, 30.0));
        assert_eq!(step.delta, Vec2::new(0.0, 30.0));
        assert_eq!(step.gesture, None);
    }

    #[test]
    fn fling_decays_and_stops() {
        let mut fling = Fling {
            velocity: Vec2::new(1000.0, 0.0),
        };
        let mut frames = 0;
        while let Some(delta) = fling.step(1.0 / 60.0) {
            assert!(delta.x > 0.0);
            frames += 1;
            assert!(frames < 200, "the fling never stopped");
        }
        assert!(fling.velocity.length() < FLING_STOP_SPEED);
    }
}
