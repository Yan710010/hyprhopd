//! Bisect mode: the candidate rectangle shrinks to a quarter on each key press, and the
//! pointer jumps to the middle of the quarter the pressed corner names. Space ends the mode
//! and continues in normal mode from there, for fine-tuning and clicking; backspace undoes
//! a step.
//!
//! Bisect mode's keys live in a submap of their own, so they're bound like normal mode's.
//! Its overlay never takes the keyboard, since the submap does: a keyboard-exclusive layer
//! would also swallow the pointer (hyprwm/Hyprland#14136).

use log::{error, info, warn};
use smithay_client_toolkit::shell::wlr_layer::LayerSurface;
use wayland_client::{
    QueueHandle,
    protocol::{wl_pointer::ButtonState, wl_shm},
};

use crate::hyprland::{self, Monitor};
use crate::overlay::Overlay;
use crate::render::Rect;
use crate::{Action, MouseButton, State};

/// Which quarter of the candidate rectangle to keep. Both axes halve, so one of these is
/// one key press, unlike normal mode's one-direction-per-key movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quadrant {
    UpLeft,
    UpRight,
    DownLeft,
    DownRight,
}

/// A rectangle in layout coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bound {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bound {
    pub fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// The quarter at `quadrant`.
    pub fn quarter(self, quadrant: Quadrant) -> Bound {
        let (half_width, half_height) = (self.width / 2.0, self.height / 2.0);
        let (x, y) = match quadrant {
            Quadrant::UpLeft => (self.x, self.y),
            Quadrant::UpRight => (self.x + half_width, self.y),
            Quadrant::DownLeft => (self.x, self.y + half_height),
            Quadrant::DownRight => (self.x + half_width, self.y + half_height),
        };
        Bound {
            x,
            y,
            width: half_width,
            height: half_height,
        }
    }

    /// Where the rectangle ends up after `quadrants`, oldest first.
    pub fn after(self, quadrants: &[Quadrant]) -> Bound {
        quadrants
            .iter()
            .fold(self, |bound, &quadrant| bound.quarter(quadrant))
    }
}

pub struct BisectMode {
    /// The overlay covering the monitor being bisected.
    pub overlay: Overlay,
    /// The monitor's rectangle in layout coordinates, which bisecting starts from.
    screen: Bound,
    /// Quadrants picked so far, oldest first.
    history: Vec<Quadrant>,
    /// Top-left corner and size of the whole monitor layout, which absolute pointer
    /// motion is relative to.
    layout: (f64, f64, f64, f64),
    /// The overlay's size, known once Hyprland has configured it.
    size: Option<(u32, u32)>,
    /// Mouse buttons currently pressed through bisect mode.
    buttons_down: Vec<MouseButton>,
}

impl BisectMode {
    pub fn bound(&self) -> Bound {
        self.screen.after(&self.history)
    }
}

impl State {
    /// Starts bisecting on the monitor the pointer is on, leaving normal mode if it's on.
    pub fn enter_bisect_mode(&mut self, qh: &QueueHandle<State>) {
        if self.pane.is_some() || self.window.is_some() {
            return;
        }
        if self.bisect.is_some() {
            return;
        }
        let Some(submap) = self.bisect_submap.clone() else {
            error!("bisect mode is unavailable, its submap isn't installed");
            return;
        };
        let monitors = match hyprland::monitors() {
            Ok(monitors) => monitors,
            Err(err) => {
                warn!("cannot list monitors: {err}");
                return;
            }
        };
        let pointer = hyprland::cursor_position().unwrap_or_else(|err| {
            warn!("cannot read the pointer position: {err}");
            (f64::NAN, f64::NAN)
        });
        let monitor = monitor_under(&monitors, pointer.0, pointer.1)
            .or_else(|| monitors.iter().find(|monitor| monitor.focused));
        let Some(monitor) = monitor else {
            warn!("bisect mode: no monitor to bisect");
            return;
        };
        let (width, height) = monitor.logical_size();
        let screen = Bound {
            x: f64::from(monitor.x),
            y: f64::from(monitor.y),
            width,
            height,
        };
        // Made before the submap is entered: if entering fails, dropping the layer surface
        // is what takes it off the screen again.
        let Some(layer) = self.overlay_layer(&monitor.name, false, qh) else {
            return;
        };
        // Normal mode's submap would still be active, and bisect's keys aren't in it.
        if self.mode.is_some() {
            self.exit_mode();
        }
        if let Err(err) = hyprland::enter_submap(&submap) {
            error!("cannot enter submap {submap}: {err}");
            return;
        }
        let overlay = Overlay::new(
            layer,
            self.alpha_modifier.as_ref(),
            self.config.animations.pane_in,
            qh,
        );
        info!("bisect mode on {} ({width:.0}x{height:.0})", monitor.name);
        self.bisect = Some(BisectMode {
            overlay,
            screen,
            history: Vec::new(),
            layout: hyprland::layout_bounds(&monitors),
            size: None,
            buttons_down: Vec::new(),
        });
        self.jump_to_bound();
    }

    /// Keeps `quadrant` of the candidate rectangle and jumps to the middle of it.
    pub fn bisect_step(&mut self, quadrant: Quadrant) {
        let Some(bisect) = self.bisect.as_mut() else {
            return;
        };
        bisect.history.push(quadrant);
        // The pointer moves first, so it never waits for the redraw.
        self.jump_to_bound();
        self.draw_bisect();
    }

    /// Undoes the last step, returning to the rectangle that was there before it.
    pub fn bisect_back(&mut self) {
        let Some(bisect) = self.bisect.as_mut() else {
            return;
        };
        if bisect.history.pop().is_none() {
            return;
        }
        self.jump_to_bound();
        self.draw_bisect();
    }

    /// Leaves bisect mode, then starts normal mode at the middle of the last rectangle, so
    /// the pointer can be fine-tuned from there.
    pub fn finish_bisect(&mut self) {
        if self.bisect.is_none() {
            return;
        }
        self.release_bisect_buttons();
        let Some(bisect) = self.bisect.take() else {
            return;
        };
        self.retire(bisect.overlay, self.config.animations.pane_out);
        info!("bisect mode off");
        if self.submap.is_some() {
            // Normal mode's submap replaces bisect's. Resetting one first would post a
            // submap event that then ends the new normal mode again.
            self.enter_normal_mode();
        } else if let Err(err) = hyprland::reset_submap() {
            error!("cannot leave the submap: {err}");
        }
    }

    /// Presses and releases mouse buttons while bisecting, so a click lands wherever the
    /// pointer was last put.
    pub fn set_bisect_button(&mut self, button: MouseButton, pressed: bool) {
        let timestamp = self.timestamp();
        let Some(bisect) = self.bisect.as_mut() else {
            return;
        };
        let held = bisect.buttons_down.iter().position(|&down| down == button);
        match (pressed, held) {
            (true, None) => {
                bisect.buttons_down.push(button);
                self.send_button(timestamp, button, ButtonState::Pressed);
            }
            (false, Some(index)) => {
                bisect.buttons_down.swap_remove(index);
                self.send_button(timestamp, button, ButtonState::Released);
            }
            _ => {}
        }
    }

    /// Releases any button still held, so leaving the mode can't leave one pressed.
    fn release_bisect_buttons(&mut self) {
        let timestamp = self.timestamp();
        let Some(bisect) = self.bisect.as_mut() else {
            return;
        };
        for button in std::mem::take(&mut bisect.buttons_down) {
            self.send_button(timestamp, button, ButtonState::Released);
        }
    }

    /// Leaves bisect mode and the submap, without starting another mode.
    pub fn cancel_bisect(&mut self) {
        if self.end_bisect() {
            info!("bisect mode off");
        }
    }

    /// Takes the overlay down and leaves the submap. Returns whether a mode was on.
    fn end_bisect(&mut self) -> bool {
        if self.bisect.is_none() {
            return false;
        }
        self.release_bisect_buttons();
        if hyprland::current_submap().is_ok_and(|name| Some(name) == self.bisect_submap)
            && let Err(err) = hyprland::reset_submap()
        {
            error!("cannot leave the submap: {err}");
        }
        let Some(bisect) = self.bisect.take() else {
            return false;
        };
        self.retire(bisect.overlay, self.config.animations.pane_out);
        true
    }

    /// Moves the pointer to the middle of the current candidate rectangle.
    fn jump_to_bound(&self) {
        let Some(bisect) = self.bisect.as_ref() else {
            return;
        };
        let (x, y) = bisect.bound().center();
        self.jump_pointer(x, y, bisect.layout);
    }

    pub fn bisect_configured(&mut self, (width, height): (u32, u32)) {
        if let Some(bisect) = self.bisect.as_mut() {
            bisect.size = Some((width, height));
            self.draw_bisect();
        }
    }

    fn draw_bisect(&mut self) {
        let Some((width, height, canvas)) = self.bisect_canvas() else {
            return;
        };
        let labels = self.bisect_labels(canvas);
        let style = &self.config.pane.style;
        let (buffer, pixels) = match self.pool.create_buffer(
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Argb8888,
        ) {
            Ok(created) => created,
            Err(err) => {
                error!("cannot allocate the overlay: {err}");
                return;
            }
        };
        self.renderer
            .draw_bisect(pixels, width, height, canvas, &labels, style);
        if let Some(bisect) = self.bisect.as_mut()
            && let Err(err) = bisect.overlay.show(buffer, (width, height), &self.qh)
        {
            error!("cannot show the overlay: {err}");
        }
    }

    /// The overlay's size and the candidate rectangle on it, in canvas pixels. Nothing
    /// until Hyprland has configured the overlay.
    fn bisect_canvas(&self) -> Option<(u32, u32, Rect)> {
        let bisect = self.bisect.as_ref()?;
        let (width, height) = bisect.size.filter(|&(w, h)| w > 0 && h > 0)?;
        let bound = bisect.bound();
        // Layout coordinates are logical pixels, and the canvas is the monitor in buffer
        // pixels, so the rectangle is stretched by however much the two differ.
        let scale =
            |value: f64, length: f64, pixels: u32| (value * f64::from(pixels) / length) as f32;
        Some((
            width,
            height,
            Rect {
                x: scale(bound.x - bisect.screen.x, bisect.screen.width, width),
                y: scale(bound.y - bisect.screen.y, bisect.screen.height, height),
                width: scale(bound.width, bisect.screen.width, width),
                height: scale(bound.height, bisect.screen.height, height),
            },
        ))
    }

    /// The quarter keys and where to centre them: next to the middle of `canvas`, one in
    /// each quarter, in the pane mode's font size's terms.
    fn bisect_labels(&self, canvas: Rect) -> Vec<(char, (f32, f32))> {
        let gap = self.config.pane.style.font.size * 1.5;
        let (middle_x, middle_y) = (
            canvas.x + canvas.width / 2.0,
            canvas.y + canvas.height / 2.0,
        );
        [
            (Quadrant::UpLeft, (middle_x - gap, middle_y - gap)),
            (Quadrant::UpRight, (middle_x + gap, middle_y - gap)),
            (Quadrant::DownLeft, (middle_x - gap, middle_y + gap)),
            (Quadrant::DownRight, (middle_x + gap, middle_y + gap)),
        ]
        .into_iter()
        .filter_map(|(quadrant, at)| {
            let key = self
                .config
                .bisect
                .key_for(Action::BisectQuarter(quadrant))?;
            // Key names like "comma" have no single letter to show.
            let mut chars = key.chars();
            match (chars.next(), chars.next()) {
                (Some(label), None) => Some((label, at)),
                _ => None,
            }
        })
        .collect()
    }

    pub fn owns_bisect_layer(&self, layer: &LayerSurface) -> bool {
        self.bisect
            .as_ref()
            .is_some_and(|bisect| &bisect.overlay.layer == layer)
    }
}

/// The monitor whose layout rectangle contains `(x, y)`; a NaN never matches.
fn monitor_under(monitors: &[Monitor], x: f64, y: f64) -> Option<&Monitor> {
    monitors.iter().find(|monitor| {
        let (width, height) = monitor.logical_size();
        let (left, top) = (f64::from(monitor.x), f64::from(monitor.y));
        (left..left + width).contains(&x) && (top..top + height).contains(&y)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> Bound {
        Bound {
            x: 100.0,
            y: 50.0,
            width: 1000.0,
            height: 800.0,
        }
    }

    #[test]
    fn quarters_keep_their_corner() {
        assert_eq!(
            screen().quarter(Quadrant::UpLeft),
            Bound {
                x: 100.0,
                y: 50.0,
                width: 500.0,
                height: 400.0
            }
        );
        assert_eq!(
            screen().quarter(Quadrant::UpRight),
            Bound {
                x: 600.0,
                y: 50.0,
                width: 500.0,
                height: 400.0
            }
        );
        assert_eq!(
            screen().quarter(Quadrant::DownLeft),
            Bound {
                x: 100.0,
                y: 450.0,
                width: 500.0,
                height: 400.0
            }
        );
        assert_eq!(
            screen().quarter(Quadrant::DownRight),
            Bound {
                x: 600.0,
                y: 450.0,
                width: 500.0,
                height: 400.0
            }
        );
    }

    #[test]
    fn the_centre_is_the_middle_of_the_quarter() {
        assert_eq!(
            screen().quarter(Quadrant::DownRight).center(),
            (850.0, 650.0)
        );
        assert_eq!(screen().center(), (600.0, 450.0));
    }

    #[test]
    fn steps_shrink_by_four_each_time() {
        let bound = screen().after(&[Quadrant::DownLeft, Quadrant::UpRight]);
        assert_eq!(
            bound,
            Bound {
                x: 350.0,
                y: 450.0,
                width: 250.0,
                height: 200.0
            }
        );
    }

    #[test]
    fn nothing_pressed_is_the_whole_monitor() {
        assert_eq!(screen().after(&[]), screen());
    }
}
