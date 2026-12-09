//! `touch` — fingers instead of a mouse: taps, drags, long presses, pinches.
//!
//! ```sh
//! cargo run -p kasumi-demo --example touch
//! ```
//!
//! Touch needs no widget-specific code. The runtime turns a raw finger sample
//! into the ordinary pointer stream, so every control in the gallery already
//! answers a fingertip:
//!
//! - a tap presses and releases the control under the finger, which makes it a
//!   click; a near miss is still accepted because small controls are widened to
//!   a fingertip-sized target,
//! - dragging across a scroll view scrolls it, and releasing with speed keeps
//!   it gliding (fling momentum),
//! - resting a finger opens the same context menu a right click would,
//! - two fingers report `GestureEvent::Pinch` / `Rotate` through
//!   `Ui::gestures()`, which is how the preview above zooms.
//!
//! `Response::touched()` marks interactions that came from a finger, and
//! `Response::multi_tap()` flags a completed double or triple tap.

use kasumi::App;
use kasumi::prelude::*;
use kasumi_backend::run;

#[path = "shared/mod.rs"]
mod shared;

use shared::{code, heading, micro, note, options};

/// Zoom and pan of the preview card, in the preview's own 0..1 space.
#[derive(Clone, Copy)]
struct View {
    zoom: f32,
    center: (f32, f32),
}

impl View {
    const IDENTITY: View = View {
        zoom: 1.0,
        center: (0.5, 0.5),
    };

    fn clamped(self) -> Self {
        let zoom = self.zoom.clamp(0.5, 4.0);
        let half = 0.5 / zoom;
        Self {
            zoom,
            center: (
                self.center.0.clamp(half, 1.0 - half),
                self.center.1.clamp(half, 1.0 - half),
            ),
        }
    }
}

struct TouchDemo;

impl App for TouchDemo {
    fn view(&mut self, ui: &mut Ui) {
        let theme = ui.theme().clone();
        let view = ui.state(|| View::IDENTITY);
        let taps = ui.state(|| 0u32);
        let long_presses = ui.state(|| 0u32);
        let pinch_total = ui.state(|| 1.0f32);
        let log = ui.state(Vec::<(String, String)>::new);
        let touched = ui.state(|| None::<usize>);

        // Gestures cover the whole window and are reported after the fact, so
        // they are applied before the widgets that display them are declared.
        // The list is copied out because `ui.gestures()` borrows the frame.
        let gestures = ui.gestures().to_vec();
        let mut view_value = view.get().clamped();
        let mut changed = false;
        for gesture in gestures {
            let (kind, detail) = match gesture {
                GestureEvent::Tap { count, position } => {
                    taps.update(|taps| *taps += 1);
                    if count >= 2 {
                        // A double tap resets the zoom, like a photo viewer.
                        view_value = View::IDENTITY;
                        changed = true;
                    }
                    (
                        if count >= 2 { "multi-tap" } else { "tap" }.to_owned(),
                        format!("×{count} at {:.0}, {:.0}", position.x, position.y),
                    )
                }
                GestureEvent::LongPress { position } => {
                    long_presses.update(|count| *count += 1);
                    (
                        "long press".to_owned(),
                        format!("at {:.0}, {:.0}", position.x, position.y),
                    )
                }
                GestureEvent::Pan {
                    delta, fingers: 2, ..
                } => {
                    // Two-finger panning moves the preview; a one-finger drag
                    // scrolls the page instead.
                    view_value.center.0 -= delta.x / 400.0 / view_value.zoom;
                    view_value.center.1 -= delta.y / 400.0 / view_value.zoom;
                    changed = true;
                    (
                        "pan ×2".to_owned(),
                        format!("Δ {:.1}, {:.1}", delta.x, delta.y),
                    )
                }
                GestureEvent::Pan { delta, .. } => (
                    "drag".to_owned(),
                    format!("Δ {:.1}, {:.1}", delta.x, delta.y),
                ),
                GestureEvent::Pinch { scale, .. } => {
                    view_value.zoom = (view_value.zoom * scale).clamp(0.5, 4.0);
                    pinch_total.update(|total| *total *= scale);
                    changed = true;
                    ("pinch".to_owned(), format!("×{scale:.3}"))
                }
                GestureEvent::Rotate { delta, .. } => {
                    ("rotate".to_owned(), format!("{:.1}°", delta.to_degrees()))
                }
            };
            log.update(|lines| {
                lines.insert(0, (kind, detail));
                lines.truncate(8);
            });
        }
        if changed {
            view.set(view_value.clamped());
        }
        let view_value = view.get().clamped();

        shared::page(
            ui,
            "Touch",
            "tap · drag · long press · pinch · rotate",
            "touch",
            |ui| {
                ui.card(
                    Card::elevated()
                        .padding(theme.spacing.lg)
                        .gap(theme.spacing.md),
                    |ui| {
                        heading(ui, "Pinch to zoom, two fingers to pan", "Ui::gestures");
                        note(
                            ui,
                            "Every sample below is a plain gesture event. The preview is a \
                             container driven by application state, not a special widget: pinch \
                             changes the zoom, two-finger pan moves the centre and a double tap \
                             resets both.",
                        );
                        let zoom = view_value.zoom;
                        let side = 150.0 * zoom;
                        ui.stack(|ui| {
                            ui.height(220.0)
                                .width_full()
                                .clip()
                                .radius(theme.shape.medium)
                                .background(theme.colors.surface_container_lowest);
                            ui.center(|ui| {
                                ui.width(side)
                                    .height(side)
                                    .radius(side * 0.25)
                                    .background(theme.colors.primary_container);
                                ui.center(|ui| {
                                    ui.width(side * 0.44)
                                        .height(side * 0.44)
                                        .radius(side * 0.22)
                                        .background(theme.colors.primary);
                                });
                            });
                            ui.row(|ui| {
                                ui.width_full()
                                    .height_full()
                                    .align_items(Align::End)
                                    .padding(10.0);
                                micro(
                                    ui,
                                    format!(
                                        "zoom {:.2}× · centre {:.2}, {:.2}",
                                        zoom, view_value.center.0, view_value.center.1
                                    ),
                                );
                            });
                        });
                        ui.row(|ui| {
                            ui.width_full().gap(12.0).align_items(Align::Center);
                            if ui.add(Button::new("Reset").filled()).clicked() {
                                view.set(View::IDENTITY);
                            }
                            ui.spacer();
                            micro(
                                ui,
                                format!(
                                    "taps {} · long presses {} · pinch ×{:.2}",
                                    taps.get(),
                                    long_presses.get(),
                                    pinch_total.get()
                                ),
                            );
                        });
                    },
                );

                ui.card(Card::outlined().padding(theme.spacing.lg), |ui| {
                    heading(ui, "Drag, fling and scroll", "ScrollKind::Touch");
                    note(
                        ui,
                        "Drag this list with one finger: the content follows the finger and a \
                         fast release keeps it gliding. A tap still selects a row, because the \
                         drag only begins once the finger passes the slop, so a slightly shaky \
                         tap does not scroll.",
                    );
                    let list = ui.scroll(
                        ScrollView::vertical().size(Length::Percent(100.0), 200.0),
                        |ui| {
                            ui.width_full().gap(2.0);
                            for row in 0..40usize {
                                ui.keyed(row, |ui| {
                                    let response = ui.row(|ui| {
                                        ui.clickable();
                                        ui.width_full()
                                            .height(44.0)
                                            .padding_xy(12.0, 0.0)
                                            .align_items(Align::Center);
                                        ui.label(format!("Row {row}"));
                                        ui.spacer();
                                        micro(
                                            ui,
                                            if touched.get() == Some(row) {
                                                "touched"
                                            } else {
                                                "—"
                                            },
                                        );
                                    });
                                    if response.touched() || response.clicked() {
                                        touched.set(Some(row));
                                    }
                                });
                            }
                        },
                    );
                    micro(
                        ui,
                        format!(
                            "offset {:.0}, {:.0} · momentum {}",
                            list.scroll_offset().x,
                            list.scroll_offset().y,
                            if ui.touch_active() { "running" } else { "idle" }
                        ),
                    );
                });

                ui.card(Card::outlined().padding(theme.spacing.lg), |ui| {
                    heading(ui, "What the runtime recognized", "GestureEvent");
                    note(
                        ui,
                        "Newest first. A long press is also delivered as a context click, which \
                         is why existing context menus open under a finger without changes.",
                    );
                    for (kind, detail) in log.get() {
                        ui.row(|ui| {
                            ui.width_full().gap(12.0).align_items(Align::Center);
                            code(ui, kind);
                            ui.spacer();
                            micro(ui, detail);
                        });
                    }
                    if log.get().is_empty() {
                        micro(ui, "no touch input yet");
                    }
                });

                ui.card(Card::outlined().padding(theme.spacing.lg), |ui| {
                    heading(ui, "Mapping", "kasumi-core");
                    note(
                        ui,
                        "One finger drives the existing pointer path, so no widget has \
                         touch-specific code. Controls that own a drag (sliders, splitters, text \
                         selection handles) keep it; text inputs pan; everything else scrolls the \
                         nearest scroll view.",
                    );
                    ui.grid(2, |ui| {
                        ui.width_full().gap(8.0);
                        for (input, result) in [
                            ("tap", "click / focus"),
                            ("double tap", "Response::multi_tap()"),
                            ("long press", "context click"),
                            ("one-finger drag", "scroll + fling"),
                            ("two-finger drag", "pan"),
                            ("pinch", "GestureEvent::Pinch"),
                            ("rotate", "GestureEvent::Rotate"),
                            ("cancelled", "no click"),
                        ] {
                            ui.row(|ui| {
                                ui.width_full().gap(8.0).align_items(Align::Center);
                                code(ui, input);
                                ui.spacer();
                                micro(ui, result);
                            });
                        }
                    });
                });
            },
        );
    }
}

fn main() -> anyhow::Result<()> {
    run(TouchDemo, options("Touch", 960.0, 820.0))
}
